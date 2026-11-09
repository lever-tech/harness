//! The UI draws on the alternate screen: the transcript from the top down, the input and its
//! status line under the last row.
#![cfg(unix)]
#![deny(
    unreachable_pub,
    clippy::pub_use,
    clippy::disallowed_types,
    clippy::disallowed_methods
)]

mod canvas;
mod edit;
mod input;
mod line;
mod palette;
mod snippet;
mod state;
mod terminal;
mod worker;

#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use terminal::require_terminal;

use lh_core::event::Task;
use lh_core::lock;
use lh_core::{
    argv::Argv,
    error::{Error, Result},
    media::Media,
};
use lh_host::view;
#[cfg(not(test))]
const START: lh_host::client::Start = lh_host::client::spawn;
#[cfg(test)]
const START: lh_host::client::Start = lh_runtime::START;
use lh_host::{
    cancel,
    client::Stop,
    clock::{Clock, Wake},
    config::{Config, Paths},
    error::PathLabel,
    file::{self, Directory},
    media::{self, Store},
    session,
};

use input::{Code, Input, Key};
#[cfg(test)]
use lh_core::record::Entry;
use lh_core::{command::Command, error::Class};
use lh_core::{
    record::Frame,
    record::Record,
    record::Settings,
    wire::{Effort, Wire},
};
use lh_front::pick::{Item, Kind, Pick};
use line::plural;
#[cfg(test)]
use line::{Line, Row, RowKind};
use palette::Drawn;
use state::{Action, Host, Meta, State};
use std::{
    io::{self},
    path::{Path, PathBuf},
    sync::{Arc, mpsc::TryRecvError},
    time::{Duration, Instant},
};
use terminal::{Temp, Terminal, program, restore};
use worker::{Message, Worker};

/// Where a thread other than the UI's panicked, for once the terminal is restored.
static PANICKED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// How often a view checks whether another process still holds the turn it follows: nothing tells
/// it.
const FOLLOW: Duration = Duration::from_millis(250);
const RETRY: Duration = Duration::from_secs(1);
const FRAME_INTERVAL: Duration = Duration::from_nanos(16_666_667);

/// Returns the rows the log's `[begin, end)` slice builds and the offset they began at, or `None`
/// when the slice holds no message.
///
/// A slice starts at a message: folded elsewhere, its first row would differ from the whole log's
/// fold (a fence, a list or a table carrying over the cut), so the rows before it are read and
/// dropped. A message's blank row belongs to the slice it opens and reaches back over the one
/// before it, so two slices meet with the one blank row a whole fold leaves.
#[cfg(test)]
fn backfilled(
    path: &Path,
    state: &State,
    begin: u64,
    end: u64,
) -> Result<Option<(u64, lh_front::Core)>> {
    let records = session::range(path, begin, end)?;
    let cut = (records.iter()).position(|(_, record)| matches!(record, Record::Message { .. }));
    let (at, from) = match cut {
        Some(index) if index > 0 => (records[index - 1].0, index),
        Some(_) => (begin, 0),
        None => return Ok(None),
    };
    let folded: Vec<Record> = (records.into_iter().skip(from))
        .map(|(_, record)| record)
        .collect();
    let mut rows = state::tests::folded(&state.view.core, &folded);
    if rows.body.is_empty() {
        return Ok(None);
    }
    // The first row of the session has nothing above it to be set apart from.
    if begin > 0 {
        rows.body.splice(
            0..0,
            vec![Row::new(0, RowKind::Paragraph, Line(Vec::new()))],
        );
    }
    Ok(Some((at, rows)))
}
/// Stops a running snippet.
const CTRL_C: Key = Key {
    control: true,
    ..Key::new(Code::Char('c'))
};

use lh_host::client::FrameDraft as Reframe;

struct Opened {
    cfg: Config,
    path: PathBuf,
    existing: bool,
    facts: lh_core::projection::Facts,
    core: lh_front::state::Core,
    client: lh_host::client::Client,
    /// The captured boundary, published only after completed materialization.
    seen: u64,
    name: Option<String>,
}

struct Ui<'a> {
    cfg: Config,
    config_path: &'a Path,
    sessions: &'a Path,
    /// The session's name. Like the profile and effort, it is a setting: recorded in the log,
    /// never sent.
    name: Option<String>,
    /// The settings as last recorded or taken from the log: what differs now is this view's
    /// change, still to be recorded.
    settled: Option<Settings>,
    settings_dirty: bool,
    /// Questions that came while the terminal was lent: asked once it is back, unless resolved
    /// or their run ended meanwhile.
    asked: Vec<lh_core::authority::Question>,
    /// What the user changed here in the frame, still to be recorded.
    reframe: Reframe,
    /// Instructions edited with ctrl-g, here or in another view: this session's own until it
    /// applies the config or another opens.
    instructions: Option<String>,
    /// The shell the session's commands run through, once `/shell` changed it from the
    /// header's.
    launcher: Option<Argv>,
    header_launcher: Option<Argv>,
    path: PathBuf,
    /// The log could not be read whole. Noted once; reads go on each tick.
    lost: bool,
    completed: Option<u64>,
    /// How many messages about the log's content this view applied: tests tell a reader that
    /// took something from one that did not.
    #[cfg(test)]
    taken: usize,
    state: State,
    worker: Option<Worker>,
    /// Survives worker/socket replacement and session switching. Never evict unconfirmed
    /// receipt identities because another view holds them.
    applied_recovery: Vec<(PathBuf, lh_core::authority::Receipt)>,
    /// What the loop sleeps on beside its keys: the worker pokes it once it posted what
    /// changed, a resize too.
    wake: Arc<Wake>,
    /// The log length this view showed when its runtime went away, and when it next tries a new
    /// one.
    detached: Option<(u64, Instant)>,
    /// The first `open` is the startup line on stdout; later ones are notes.
    opened: bool,
    clock: Clock,
    env: palette::Env,
}

/// `cfg.effort`, if any, survives profile switches; `name` is the command line's, recorded as the
/// session opens (or at creation, if it does not exist yet); `prompt` is sent as the UI starts, as
/// if typed.
pub fn run(
    configuration: impl FnOnce() -> Result<(Config, Option<lh_host::client::Inspection>)> + Send,
    config_path: &Path,
    paths: &Paths,
    selected: Option<&Path>,
    name: Option<String>,
    prompt: Option<String>,
    clock: Clock,
) -> Result<()> {
    // The hook is process-wide; this executable owns its UI. A panic on the UI's own
    // thread restores the terminal and names where it happened. One on another thread
    // leaves the UI running: its joiner fails by name, and the place is printed once
    // the terminal is back.
    std::panic::set_hook(Box::new(|info| {
        let place = info
            .location()
            .map_or(String::new(), |l| format!(" at {}:{}", l.file(), l.line()));
        let thread = std::thread::current();
        match thread.name() {
            Some("main") => {
                restore();
                eprintln!("lh: InternalFailure{place}");
            }
            name => {
                let name = name.unwrap_or("unnamed");
                let mut noted = lock(&PANICKED);
                noted.get_or_insert(format!("lh: InternalFailure in {name}{place}"));
            }
        }
    }));
    let initialized = std::thread::scope(|scope| -> Result<_> {
        let clock = &clock;
        let opened = scope.spawn(move || -> Result<_> {
            let (cfg, inspection) = configuration()?;
            let path = match selected {
                Some(path) => file::absolute(path)?,
                None => session::fresh(&paths.sessions)?,
            };
            let mut ui = Ui::new(cfg.clone(), config_path, &paths.sessions, clock.clone())?;
            ui.open(cfg, path, name)?;
            drop(inspection);
            Ok(ui)
        });
        // Config/session validation and runtime connection overlap the first frame. No
        // model work or session append happens on this screen.
        let mut term = Terminal::enter(
            palette::Env::from_env().colors(&lh_core::color::Colors::default(), ""),
        )?;
        let mut starting = State::new(Meta::default(), Host::default(), clock.clone());
        starting.message = "starting runtime…".into();
        term.draw(&mut starting)?;
        let mut ui = opened.join().map_err(|_| Error::new("InternalFailure"))??;
        term.colors = ui.colors();
        let result = ui.terminal(term, prompt);
        Ok((ui, result))
    });
    drop(std::panic::take_hook());
    let noted = lock(&PANICKED).take();
    if let Some(noted) = noted {
        eprintln!("{noted}");
    }
    let (ui, result) = initialized?;
    // Nothing sent means nothing saved: name only a session that exists.
    let summary = if ui.path.exists() {
        let command = ui.resume_command(&paths.config);
        {
            let mut total = ui.state.core.usage.clone();
            total.spent(&ui.state.core.warming_usage);
            total.spent(&ui.state.core.children);
            let cost = total.cost().unwrap_or_else(|| "unknown cost".into());
            lh_host::output::text(&mut io::stdout(), &format!("Resume: {command} · {cost}\n"))
        }
    } else {
        Ok(())
    };
    result?;
    summary
}
/// Attaches a file the user adds in the editor, given as `path` from `cwd`: checked as a view
/// call's stdout is, stored at `session`, and named by its base name.
fn attach(
    path: &str,
    cwd: &Path,
    kinds: &[lh_core::media::Kind],
    session: &Path,
) -> std::result::Result<Media, String> {
    if kinds.is_empty() {
        return Err("this profile takes no files: its `media` is empty".into());
    }
    let full = cwd.join(path);
    let bytes = file::read_bytes(&full, lh_core::media::FILE_LIMIT);
    let bytes = bytes.map_err(|error| format!("{path}: {}", error.name()))?;
    let name =
        (full.file_name().and_then(|name| name.to_str())).filter(|name| lh_core::media::name(name));
    let name = name.ok_or_else(|| format!("{path}: its name cannot be shown"))?;
    let mut media = media::detect(&bytes, kinds, path)?;
    media.name = Some(name.into());
    let stored = Directory::open(session).and_then(|dir| media.store(&dir, &bytes));
    stored.map_err(|error| format!("{path}: {} while storing it", error.name()))?;
    Ok(media)
}
/// Returns the item to step to among `open`, the sessions that run or finished unseen, from `here`,
/// the one shown: the next, or the one before, wrapping round. It is `None` when that is the only
/// one, and the first or the last when none is shown.
fn stepped(open: &[usize], here: Option<usize>, back: bool) -> Option<usize> {
    let Some(at) = here.and_then(|here| open.iter().position(|&index| index == here)) else {
        return Some(match back {
            true => open[open.len() - 1],
            false => open[0],
        });
    };
    let step = match back {
        true => (at + open.len() - 1) % open.len(),
        false => (at + 1) % open.len(),
    };
    (step != at).then_some(open[step])
}

/// Puts `note` first, then what the change does to the provider's cache, if any.
fn noted(note: String, cache: Option<String>) -> String {
    match cache {
        Some(cache) => format!("{note}; {cache}"),
        None => note,
    }
}

/// Joins complete source pieces and hard code lines; a clipped prefix gives no text.
fn fence_text(body: &[lh_front::line::Row], at: usize) -> Option<String> {
    use lh_front::line::RowKind;
    let start = (0..=at)
        .rev()
        .find(|index| matches!(body[*index].kind, RowKind::FenceOpen { .. }))?;
    let end =
        (start + 1..body.len()).find(|index| matches!(body[*index].kind, RowKind::FenceClose))?;
    let mut text = String::new();
    let mut previous: Option<&lh_front::line::Row> = None;
    for row in &body[start + 1..end] {
        if !matches!(row.kind, RowKind::FenceBody) {
            continue;
        }
        let continues = previous.is_some_and(|p| {
            p.part.end == row.part.start
                && p.part.end < p.part.total
                && p.origin.map(|o| (o.index, o.row)) == row.origin.map(|o| (o.index, o.row))
        });
        if !continues
            && (row.part.start != 0 || previous.is_some_and(|p| p.part.end != p.part.total))
        {
            return None;
        }
        if previous.is_some() && !continues {
            text.push('\n');
        }
        text.push_str(&row.line.text());
        previous = Some(row);
    }
    if previous.is_some_and(|p| p.part.end != p.part.total) {
        return None;
    }
    Some(text)
}

impl<'a> Ui<'a> {
    fn worker(&self) -> Result<&Worker> {
        self.worker.as_ref().ok_or(Error::new("RuntimeUnavailable"))
    }
    fn new(cfg: Config, config_path: &'a Path, sessions: &'a Path, clock: Clock) -> Result<Self> {
        let mut state = State::new(Meta::default(), Host::default(), clock.clone());
        Self::bound(&mut state, &cfg);
        Ok(Ui {
            env: palette::Env::from_env(),
            cfg,
            config_path,
            sessions,
            name: None,
            settled: None,
            settings_dirty: true,
            asked: Vec::new(),
            reframe: Reframe::default(),
            instructions: None,
            launcher: None,
            header_launcher: None,
            path: PathBuf::new(),
            lost: false,
            completed: None,
            #[cfg(test)]
            taken: 0,
            state,
            worker: None,
            applied_recovery: Vec::new(),
            wake: Wake::new()?,
            detached: None,
            opened: false,
            clock,
        })
    }
    fn use_config(&mut self, mut cfg: Config) {
        // A config read again keeps this process's `--auto`: only the user who passed it
        // can lift it. The shell is the session's, not the file's.
        cfg.auto = self.cfg.auto;
        cfg.shell = self.cfg.shell.take();
        Self::bound(&mut self.state, &cfg);
        self.cfg = cfg;
    }
    fn bound(state: &mut State, cfg: &Config) {
        state.keys = cfg.ui.keys.clone();
        state.core.aliases = cfg.ui.commands.clone();
    }
    fn meta(&self) -> (Meta, Host) {
        let meta = view::banner(
            &self.cfg,
            self.name.clone(),
            session::id::id(self.sessions, &self.path),
            self.launcher_in_effect().as_ref(),
            None,
        );
        let host = Host {
            snippets: self.cfg.ui.snippets.clone(),
            // Local files a prompt names resolve against lh's own directory, the one a
            // spawned command inherits.
            cwd: std::env::current_dir().unwrap_or_default(),
            home: std::env::var_os("HOME").map(PathBuf::from),
            // Set by tmux itself in every pane it runs.
            tmux: std::env::var_os("TMUX").is_some(),
        };
        (meta, host)
    }
    /// Builds the command that reopens this session, which keeps its own profile and model.
    fn resume_command(&self, default_config: &Path) -> String {
        let mut words = vec!["lh".to_owned()];
        if self.config_path != default_config {
            let config = self.config_path.to_string_lossy();
            words.push(format!("--config {}", lh_core::text::shell_word(&config)));
        }
        let session = session::id::argument(Some(self.sessions), &self.path);
        words.push(format!("--session {}", lh_core::text::shell_word(&session)));
        words.join(" ")
    }
    /// Draws the config's colors as this terminal shows them, with this session's accent from
    /// its pool: its id is the seed, so the color is the same in every view and every rerun.
    fn colors(&self) -> Drawn {
        self.env.colors(&self.cfg.ui.colors, &self.state.meta.id)
    }
    fn terminal(&mut self, mut term: Terminal, prompt: Option<String>) -> Result<()> {
        let _resize = cancel::Resize::install(self.wake.fd())?;
        let sent = prompt.map_or(Ok(false), |text| self.act(Action::Send(text), &mut term));
        let result = sent.and_then(|_| self.interact(&mut term));
        // Transfer deferred settings while the view still has its connection;
        // then detach without cancelling the accepted turn.
        self.settle();
        self.worker = None;
        drop(term);
        result
    }
    /// Reads the log older than the rows kept, folds it into rows as a replay would,
    /// and puts them before the ones it has, so scrolling back reaches the session's
    /// first row.
    fn backfill(&mut self) -> Result<()> {
        let worker = self.worker()?;
        match self.state.page_owner(&worker.owner(), false) {
            Ok(true) => Ok(()),
            Err(error) if error.name() == "SessionChanged" => {
                self.reload();
                Ok(())
            }
            Err(error) => Err(error),
            Ok(false) => Err(Error::new("ProjectionHead")),
        }
    }
    /// Shows the log's newest records again, as a replay does: how a new width finds the rows
    /// it reflowed.
    fn relaid(&mut self) -> Result<()> {
        self.state.local.wrap_width = 0;
        self.state.local.repaint = true;
        Ok(())
    }
    /// A resize moves the rows a reflow put elsewhere; the next draw writes every row again at
    /// the new width.
    fn resized(&mut self, term: &mut Terminal) -> Result<bool> {
        if !term.resized()? {
            return Ok(false);
        }
        self.state.view.invalidate_presentation();
        self.state.local.selection = None;
        self.state.local.wrap_width = 0;
        Ok(true)
    }
    fn interact(&mut self, term: &mut Terminal) -> Result<()> {
        let mut dirty = true;
        // The running turn's seconds and spinner step, redrawn as either changes.
        let mut tick = None;
        // Rendering follows physical display time; LH_CLOCK controls model and spinner
        // policy, but must not freeze repaint after a key arrives.
        let frame_clock = Clock::default();
        let mut next_frame = frame_clock.now();
        loop {
            cancel::check(&cancel::CANCELLED)?;
            // The rows this tick adds began at the log length it read from: a read back
            // continues where the oldest of them started.
            dirty |= self.drain(Some(term))?;
            dirty |= self.released();
            dirty |= self.state.expired();
            // A change the turn deferred applies as soon as this view learns the turn
            // is over, whatever ended it.
            if !self.working() {
                self.settle();
            }
            dirty |= self.resized(term)?;
            let now = self.state.tick();
            dirty |= std::mem::replace(&mut tick, now) != now;
            if self.state.core.detached && self.state.local.scroll == 0 {
                let client = self.worker.as_ref().map(Worker::owner);
                match client.map(|client| self.state.page_owner(&client, true)) {
                    Some(Ok(true)) => {
                        self.state.local.wrap_width = 0;
                        dirty = true;
                    }
                    Some(Err(error)) => return Err(error),
                    _ => {
                        dirty |= self.reload_view(false);
                    }
                }
            }
            if dirty && frame_clock.now() >= next_frame {
                term.draw(&mut self.state)?;
                next_frame = frame_clock.now() + FRAME_INTERVAL;
                dirty = false;
                if term.wants() && !self.state.core.exhausted {
                    self.backfill()?;
                    dirty = true;
                }
            }
            if self.reconnect() {
                dirty = true;
                continue;
            }
            let wait = if dirty {
                let frame = next_frame.saturating_duration_since(frame_clock.now());
                Some(self.sleep().map_or(frame, |other| frame.min(other)))
            } else {
                self.sleep()
            };
            let inputs = term.keys.batch(&self.wake, wait)?;
            dirty |= self.resized(term)?;
            let mut answered = false;
            for input in inputs {
                dirty = true;
                let action = match input {
                    // A question that waits takes a key or a paste first; what
                    // it does not take goes where it would without one.
                    Input::Key(_) | Input::Paste(_) => self.state.press(&input, self.clock.now()),
                    // A drag holds the cells it crossed: the selection a press on a row with no
                    // target began.
                    Input::Mouse(mouse) if mouse.code == Code::Drag => {
                        self.state.local.drag(&mouse);
                        Action::None
                    }
                    Input::Mouse(mouse) if mouse.code == Code::Release => {
                        self.copy(term);
                        Action::None
                    }
                    Input::Mouse(mouse) => self.pointer(mouse, term),
                };
                if matches!(action, Action::Answer { .. }) {
                    if answered {
                        continue;
                    }
                    answered = true;
                }
                if self.act(action, term)? {
                    return Ok(());
                }
            }
        }
    }
    fn pointer(&mut self, mouse: input::Mouse, term: &Terminal) -> Action {
        self.state.view.presented(term.presentation());
        if let Some(action) = self.state.mouse(&mouse, self.clock.now()) {
            return action;
        }
        if self
            .state
            .hit(mouse.column, mouse.row, self.state.local.height)
            .is_some()
        {
            return Action::None;
        }
        if mouse.code != Code::Click {
            return Action::None;
        }
        if self.copy_fence(mouse.row, term) {
            return Action::None;
        }
        match self.state.row_click(mouse.row) {
            Action::None => {
                self.state.local.hold(&mouse);
                Action::None
            }
            action => action,
        }
    }
    fn copy_fence(&mut self, screen_row: usize, term: &Terminal) -> bool {
        let Some(id) = self.state.local.row_id(screen_row) else {
            return false;
        };
        let body = &self.state.core.body;
        let Some(at) = body.iter().position(|row| row.id == id) else {
            return false;
        };
        if !matches!(
            body[at].kind,
            lh_front::line::RowKind::FenceBody
                | lh_front::line::RowKind::FenceOpen { .. }
                | lh_front::line::RowKind::FenceClose
        ) {
            return false;
        }
        let origin = body[at].origin;
        let complete = fence_text(body, at);
        let text = complete.map(Ok).unwrap_or_else(|| -> Result<String> {
            // A clipped code block comes from one bounded owner record. Replay only
            // that source for copying, not the log or another History.
            let origin = origin.ok_or(Error::new("ProjectionHead"))?;
            let (revision, _, _) = self
                .state
                .core
                .display
                .ok_or(Error::new("ProjectionHead"))?;
            let owner = self.worker()?.owner();
            let (source, record) = match owner.display_record(revision, origin.index) {
                lh_core::projection::Answer::Done(record) => record,
                // Another view's edit replaced the rows this block came from:
                // the copy names a row that moved, and the next one finds it.
                lh_core::projection::Answer::Stale(_) => {
                    return Err(Error::new("SessionChanged"));
                }
                lh_core::projection::Answer::Fatal(error) => return Err(error),
            };
            let head = lh_core::Head {
                first: origin.index,
                records: origin.index + 1,
                total_records: origin.index + 1,
                revision,
                end: source.end,
                ..Default::default()
            };
            let mut copy =
                lh_front::Core::new(self.state.meta.clone(), lh_front::state::WINDOW_BYTES);
            copy.seed_begin(&mut lh_front::Local::default(), &head, &state::PROGRAM);
            copy.seed_display(record, &head, origin.index, source, self.clock.moment());
            copy.seed_end(&head, None);
            let at = copy
                .body
                .iter()
                .position(|row| row.origin.is_some_and(|held| held.row == origin.row))
                .ok_or(Error::new("ProjectionHead"))?;
            fence_text(&copy.body, at).ok_or(Error::new("ProjectionHead"))
        });
        match text.and_then(|text| term.copy(&text, self.state.host.tmux)) {
            Ok(()) => self.state.message = "copied".into(),
            Err(error) => self.state.fail(&error),
        }
        true
    }
    /// Applies each recovered prompt once per full durable identity, independently of transport
    /// and delivery generation. Failed acknowledgments never undo this record.
    fn recover(&mut self, returned: &[lh_core::authority::Returned]) -> Result<Option<u64>> {
        let Some(first) = returned.first() else {
            return Ok(None);
        };
        let generation = first.sequence;
        if generation == 0 || returned.iter().any(|entry| entry.sequence != generation) {
            return Err(Error::new(Error::RUNTIME_PROTOCOL));
        }
        let fresh: Vec<_> = returned
            .iter()
            .filter(|entry| {
                !self
                    .applied_recovery
                    .iter()
                    .any(|(path, receipt)| path == &self.path && receipt == &entry.receipt)
            })
            .cloned()
            .collect();
        if self.applied_recovery.len() + fresh.len() > 4096 {
            return Err(Error::new("RecoveryLimit"));
        }
        self.state.core.recover(&fresh)?;
        self.applied_recovery.extend(
            fresh
                .into_iter()
                .map(|entry| (self.path.clone(), entry.receipt)),
        );
        Ok(Some(generation))
    }
    /// Does what a key asked for; true means exit.
    fn act(&mut self, action: Action, term: &mut Terminal) -> Result<bool> {
        // A key is a reader's own act: a refusal after it is a new situation.
        self.state.view.intent();
        match action {
            Action::None => {}
            Action::Latest => {
                self.reload_view(false);
            }
            Action::Send(text) => {
                self.refresh();
                let seen = self.worker.as_ref().map(Worker::seen);
                let result = self
                    .worker
                    .as_mut()
                    .ok_or(Error::new("RuntimeUnavailable"))
                    .and_then(|worker| worker.submit(&self.cfg, &text, seen));
                match result {
                    Ok(true) => self.state.queued(&text),
                    Ok(false) => {
                        self.state.activity = Some("working");
                        self.state.since = (self.worker.as_ref())
                            .map(|worker| self.clock.moment_at(worker.started));
                    }
                    Err(error) => {
                        self.state.fail(&error);
                        self.state.prompt.set(text);
                        self.state.note(match (error.name(), error.class()) {
                            ("RuntimeChanged", _) => {
                                "the turn changed; the prompt is back, send again"
                            }
                            // The command went out and its answer did not
                            // come back: the runtime may have taken it.
                            (Error::RUNTIME_DISCONNECTED, _) => "not sent; the prompt is back",
                            (_, Class::Uncertain) => {
                                "may have been sent; check the transcript before sending again"
                            }
                            _ => "the prompt is back",
                        });
                    }
                }
            }
            Action::SendNow => {
                let result = self.worker().and_then(Worker::send_now);
                match result {
                    Ok(true) => {
                        self.state.model_stopped();
                        self.state.activity = Some("interrupting");
                    }
                    Ok(false) => self.state.message = "nothing to interrupt now".into(),
                    Err(error) => self.state.fail(&error),
                }
            }
            Action::Run(command) => return Ok(self.run(command, false, term)),
            Action::Confirmed(command) => return Ok(self.run(command, true, term)),
            Action::Pick(name, text) => {
                if let Err(error) = self.choose(name, &text, false, false) {
                    self.state.fail(&error);
                }
            }
            Action::Edit => self.edit(term),
            Action::View(name) => self.view(&name, term),
            Action::Page(text) => self.page(&text, term),
            Action::Relay => {
                let result = (self.worker.as_ref())
                    .ok_or(Error::new("RuntimeUnavailable"))
                    .and_then(|worker| {
                        self.state.view.relay()?;
                        self.state.drive(&worker.owner())
                    });
                // A click the owner refuses reseeds the window inside
                // `drive`, and asks the block again by its key.
                if let Err(error) = result {
                    self.state.fail(&error);
                }
            }
            Action::Snippet(start, word, room, runs) => {
                // The word is the core's; the file it names is this host's.
                let text = match snippet::complete(&word, &self.state.host) {
                    Ok(Some(snippet::Found::One { path, .. })) => {
                        snippet::text(&path, room, runs, || self.output(&path, room, term))
                    }
                    Ok(_) => Err(Error::new(Error::FILE_NOT_FOUND)),
                    Err(error) => Err(error),
                };
                self.state.insert(start, text);
            }
            Action::Answer { run, id, choice } => {
                let result = self
                    .worker()
                    .and_then(|worker| worker.answer(run, id, choice));
                if let Err(error) = result {
                    self.state.fail(&error);
                }
                self.state.show(self.clock.now());
            }
            Action::Cancel => self.cancel(),
            Action::Step(back) => {
                if let Err(error) = self.step(back) {
                    self.state.fail(&error);
                }
            }
            Action::Quit => return Ok(true),
        }
        Ok(false)
    }
    /// Returns what the executable snippet at `path` prints: it runs locally, never
    /// through the session's shell, in lh's own directory with the commands' variables
    /// and time limit. A turn goes on meanwhile, and Ctrl-C stops it.
    fn output(&mut self, path: &Path, limit: usize, term: &mut Terminal) -> Result<Vec<u8>> {
        let cfg = self.cfg.clone();
        let (flag, clock) = (&cancel::Flag::new(false), self.clock.clone());
        self.state.message = "running the snippet; Ctrl-C stops it".into();
        term.draw(&mut self.state)?;
        std::thread::scope(|scope| {
            let run = scope.spawn(move || view::snippet(&cfg, path, limit, flag, &clock));
            let mut fault = None;
            let mut retained = Vec::new();
            let mut retained_bytes = 0;
            while !run.is_finished() {
                if fault.is_none()
                    && let Err(error) = self.follow_lent()
                {
                    fault = Some(error);
                }
                let stop = match term.keys.read(Duration::ZERO) {
                    Ok(Some(Input::Key(key))) if key == CTRL_C => true,
                    Ok(Some(input)) => {
                        retained_bytes += match &input {
                            Input::Paste(Some(text)) => text.len(),
                            _ => 8,
                        };
                        if retained_bytes <= lh_front::prompt::INPUT_LIMIT {
                            retained.push(input);
                            false
                        } else {
                            fault = Some(Error::new("InputLimit"));
                            true
                        }
                    }
                    Ok(None) => false,
                    Err(error) => {
                        fault = Some(error);
                        true
                    }
                };
                if stop || fault.is_some() || cancel::check(&cancel::CANCELLED).is_err() {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let output = run.join().unwrap_or(Err(Error::new("SnippetFailed")));
            term.keys.retain(retained);
            fault.map_or(output, Err)
        })
    }
    /// Waits a little for the reader and folds what it posted, with nothing painted. It is
    /// false when there is no reader to wait for.
    fn follow_lent(&mut self) -> Result<bool> {
        let Some(worker) = self.worker.as_mut() else {
            // Only an interrupt cuts the wait short, and the caller reads it.
            let _ = (self.clock).sleep(&cancel::CANCELLED, Duration::from_millis(16));
            return Ok(false);
        };
        if !worker.wait(Duration::from_millis(16)) {
            return Ok(false);
        }
        self.drain(None)?;
        Ok(true)
    }
    fn working(&self) -> bool {
        self.worker.as_ref().is_some_and(Worker::running)
    }
    fn start(&mut self, task: Task) -> Result<()> {
        self.refresh();
        let seen = self.worker.as_ref().map(Worker::seen);
        let worker = self
            .worker
            .as_mut()
            .ok_or(Error::new("RuntimeUnavailable"))?;
        worker.admit(&self.cfg, task, seen, true)?;
        self.state.activity = Some("working");
        self.state.since = Some(self.clock.moment_at(worker.started));
        Ok(())
    }
    /// Reads the config again before a turn: what it says applies at once, but for the frame,
    /// which stays the session's until applied. One that cannot be read leaves the last.
    fn refresh(&mut self) {
        let fresh = Config::load(self.config_path, Some(&self.cfg.name))
            .and_then(|cfg| view::continued(cfg, self.cfg.effort));
        match fresh {
            Ok(mut fresh) => {
                if let Some(instructions) = &self.instructions {
                    fresh.prompts.instructions.clone_from(instructions);
                }
                self.use_config(fresh);
            }
            Err(error) => {
                let name = error.name();
                self.state
                    .note(&format!("config not read, the last stays: {name}"));
            }
        }
    }
    fn cancel(&mut self) {
        match self.worker.as_ref().map(Worker::stop) {
            Some(Ok(Some(stop @ (Stop::Stopped | Stop::Waiting { .. })))) => {
                self.state.model_stopped();
                self.state.activity = Some("cancelling");
                if let Stop::Waiting { children } = stop {
                    self.state.stopping(children);
                }
            }
            Some(Ok(Some(Stop::AlreadyStopping))) => self.state.said("still stopping"),
            Some(Ok(Some(Stop::Ended))) => self.state.said("that turn ended before this stop"),
            // A broken connection says nothing about the turn: show it.
            Some(Err(error)) => self.state.fail(&error),
            Some(Ok(None)) | None => self.state.cancel_refused(),
        }
        // Presentation remains until the owner resolves the exact question.
    }
    /// Notes that a message about the log's content was applied: tests tell a reader that took
    /// something from one that did not.
    fn took(&mut self) {
        #[cfg(test)]
        {
            self.taken += 1;
        }
    }
    /// Applies the authority's end for a run: its own memory-only `Done`, the
    /// end of the turn on screen, and the listing's completion once recorded.
    fn ended(&mut self, failure: lh_core::authority::Failure) {
        self.took();
        self.asked.retain(|question| question.run != failure.run);
        // The authority finished this run: a poll that predates our own
        // admission must not leave it as the target.
        if let Some(worker) = &mut self.worker {
            worker.finished(failure.run);
        }
        let live = self.worker.as_ref().and_then(Worker::live);
        if live.is_none_or(|live| live == failure.run) {
            // The log holds no `Done` for this run: its own record, memory
            // only, ends the turn on screen.
            if !failure.recorded
                && let Some(done) = failure.done.clone()
            {
                self.state.update(lh_core::event::Event::Record(done));
            }
            self.state.finished(&failure.result());
            self.state.end_turn();
        }
        self.settle();
        // A turn that ends here is one the reader has seen.
        if failure.recorded
            && let Some(observed) = self.completed
        {
            session::list::checked(&self.path, observed);
        }
    }
    /// Folds one covered record or live event, and says whether an edit needs a new seed.
    fn recorded(&mut self, line: worker::Seen) -> bool {
        let mut reload = false;
        // What this view already showed is not shown twice: a record it replayed itself, a
        // line another read applied, or live lines read again from their start.
        let seen = self.worker.as_ref().map_or(0, Worker::seen);
        let record = matches!(line.event, lh_core::event::Event::Record(_));
        if !line.after(seen) {
            // A record this view wrote itself is not shown again. None of them
            // moves the window's order: only an edit does, and an edit shows
            // here when this view did not write it. One this view wrote leaves
            // the order behind, and the next read of the rows shown resolves it.
            return false;
        }
        self.took();
        let end = line.log_end;
        let event = line.event;
        if matches!(&event, lh_core::event::Event::Record(Record::Done { .. })) {
            self.completed = end;
        }
        // Another view's settings are news only while this view has none
        // waiting: its own goes over the log as it records it. During a
        // turn here, the log's ones are older than what it records as it
        // ends.
        if let lh_core::event::Event::Record(Record::Settings(settings)) = &event {
            let settings = settings.clone();
            if self.working() {
                self.settled = Some(settings);
            } else if self.settled.as_ref() == Some(&self.settings()) {
                self.adopt_settings(settings);
            } else {
                self.settled = Some(settings);
            }
        }
        if let lh_core::event::Event::Record(Record::Frame(frame)) = &event
            && !self.reframe.pending()
        {
            self.take_frame(frame);
        }
        // An edit another view made replaces the conversation: read the log
        // whole and replace the rows, not add to them. An edit of this
        // view's own turn — a compaction — keeps the rows it shows.
        if matches!(event, lh_core::event::Event::Record(Record::Edit { .. })) {
            if !self.working() {
                reload = true;
            }
        } else {
            if let Some(position) = line.position {
                self.state.followed_live(event, end.unwrap_or(0), position);
            } else {
                self.state.followed(event, end.unwrap_or(0));
            }
        }
        if record && let Some(worker) = &self.worker {
            worker.rendered(end);
        }
        reload
    }
    /// Applies the worker batch; questions wait while the terminal is lent.
    fn drain(&mut self, mut term: Option<&mut Terminal>) -> Result<bool> {
        let mut changed = false;
        if term.is_some() {
            for question in std::mem::take(&mut self.asked) {
                self.ask(question);
                changed = true;
            }
        }
        // An edit or a gap replaces the conversation. Read whole once the lines this batch
        // carried are applied, so a note they hold is not lost to the replay.
        let mut reload = false;
        for taken in 0.. {
            if taken == 64 {
                // The rest waits for the next pass, which does not sleep.
                self.wake.poke();
                break;
            }
            let message = match self.worker.as_mut().map(Worker::next) {
                None => break,
                Some(Err(TryRecvError::Empty)) => break,
                Some(Err(TryRecvError::Disconnected)) => return Err(Error::new("WorkerFailed")),
                Some(Ok(message)) => message,
            };
            match message {
                Message::Replayed(_) => {} // consumed by Worker's FIFO replay fence
                Message::Resync => {
                    self.took();
                    self.state.update(lh_core::event::Event::Reset);
                    reload = true;
                }
                Message::Event(line) => reload |= self.recorded(line),
                Message::Approval(question) => match term.as_deref_mut() {
                    Some(_) => self.ask(question),
                    None => self.asked.push(question),
                },
                Message::Resolved(run, id) => {
                    self.asked
                        .retain(|question| (question.run, question.id) != (run, id));
                    self.state.resolved(run, id, self.clock.now());
                }
                Message::Returned(returned) => {
                    let generation = match self.recover(&returned) {
                        Ok(Some(generation)) => generation,
                        Ok(None) => continue,
                        Err(error) => {
                            self.state.fail(&error);
                            continue;
                        }
                    };
                    if let Some(worker) = &self.worker
                        && let Err(error) = worker.acknowledge(generation)
                    {
                        // Application is already recorded. Repeated offers retry only the
                        // acknowledgment, never insert twice.
                        self.state.fail(&error);
                    }
                }
                Message::Observed(run, through, epoch) => {
                    // Bookkeeping only: what runs is drawn from the records and from this view's
                    // own start.
                    if let Some(worker) = &mut self.worker {
                        worker.observe(run, epoch);
                        self.state.view.apply(lh_core::AuthorityEvent::Control {
                            incarnation: worker.owner().incarnation.clone(),
                            run,
                            seen: through,
                        });
                    }
                    continue;
                }
                Message::Pending(receipts, through) => {
                    if let Some(worker) = &mut self.worker {
                        self.state.pending(worker.pending(&receipts, through));
                    }
                }
                Message::Finished(failure) => self.ended(failure),
                Message::Spending(total, agents) => {
                    // The same counts and children are no news: a view told
                    // them again has nothing to redraw.
                    if self.state.children == total && self.state.agents == agents {
                        continue;
                    }
                    self.state.children = total;
                    self.state.agents = agents;
                }
                Message::Warming(warming) => {
                    if self.state.warming == warming {
                        continue;
                    }
                    self.state.warming = warming;
                }
                Message::LogFailed(failed) => {
                    if self.state.log_failed == failed {
                        continue;
                    }
                    self.state.log_failed = failed;
                }
                Message::Failed(error) => return Err(error),
                Message::Lost(error) => {
                    self.lost(&error);
                    changed = true;
                    break;
                }
            }
            changed = true;
        }
        if reload {
            self.reload();
        }
        if self.working() && self.state.activity.is_none() {
            self.state.activity = Some("working");
            if self.state.since.is_none() {
                self.state.since = Some(self.clock.moment());
            }
        }
        Ok(changed)
    }
    /// Puts the run's question to the user, unless a stop of that run came first; keys typed
    /// before it flooded in are not its answer. Children a stopped run waits for still ask.
    fn ask(&mut self, question: lh_core::authority::Question) {
        let Some(active) = self.worker.as_ref() else {
            return;
        };
        if active.stopped() && active.run() == Some(question.run) {
            return;
        }
        self.state.ask_display(question, self.clock.now());
    }
    /// Runs a `/` command, `confirmed` once its cost was asked about. It is true to exit, and
    /// failures show in the status line.
    fn run(&mut self, command: Command, confirmed: bool, term: &mut Terminal) -> bool {
        if command.name == "q" {
            return true;
        }
        let result = match command.name {
            "transcript" => self.transcript(term),
            _ => self.command(command, confirmed),
        };
        if let Err(error) = result {
            self.state.fail(&error);
        }
        (self.state.meta, self.state.host) = self.meta();
        term.colors = self.colors();
        false
    }
    fn command(&mut self, command: Command, confirmed: bool) -> Result<()> {
        match (command.name, command.arg) {
            ("help", _) => self.state.help(),
            ("cache", _) => {
                let text = lh_front::state::cache_diagnostic(
                    &self.state.warming,
                    &self.state.warming_usage,
                    self.state.warm_requests,
                    self.clock.wall_ms(),
                );
                self.state.note(&text);
            }
            (name @ ("profile" | "effort" | "session" | "rewind"), arg) => {
                self.choose(name, arg.as_deref().unwrap_or(""), true, confirmed)?;
            }
            ("name", arg) => self.set_name(arg.as_deref())?,
            ("new", name) => self.new_session(name)?,
            ("shell", text) => self.shell(text.as_deref())?,
            // Mutations of the selected history still need its writer free.
            _ if self.working() => return Err(Error::new("Busy")),
            ("archive", _) => self.retire(false, confirmed)?,
            ("delete", _) => self.retire(true, confirmed)?,
            ("compact", text) => {
                // Like every command, not echoed: the turn shows its note.
                self.state.begin();
                self.start(Task::Compact(text))?;
            }
            (name, _) => unreachable!("{name} has no handler"),
        }
        Ok(())
    }
    /// Picks what `/name text` names: the choice whose value it is, else the one choice
    /// it matches. `run` acts on it; else it goes into the prompt. Several, or none to
    /// fill in, open the list. Text matching none is acted on as it is: a hidden
    /// profile, an id in any case.
    fn choose(&mut self, name: &'static str, text: &str, run: bool, confirmed: bool) -> Result<()> {
        // A typed count is the count, never a match in a prompt's text.
        if name == "rewind" && run && !text.is_empty() {
            return self.apply(name, text, confirmed);
        }
        let items = self.choices(name)?;
        let matches = Pick::new(Kind::Argument, "", items.clone(), text).matches();
        let chosen = match items.iter().find(|item| item.value == text) {
            Some(item) => Some(item.value.clone()),
            None if text.is_empty() => None,
            None => match matches[..] {
                [one] => Some(items[one].value.clone()),
                [] if run => Some(text.to_owned()),
                _ => None,
            },
        };
        match chosen {
            Some(value) if run => self.apply(name, &value, confirmed),
            Some(value) => {
                self.state.prompt.set(format!(":{name} {value}"));
                Ok(())
            }
            None => {
                self.state.offer(name, text, items);
                Ok(())
            }
        }
    }
    /// Acts on `/name value`, `confirmed` once its cost was asked about.
    fn apply(&mut self, name: &'static str, value: &str, confirmed: bool) -> Result<()> {
        if name == "effort" {
            return self.set_effort(value);
        }
        // The rest change the session, which a turn holds.
        if name != "session" && self.working() {
            return Err(Error::new("Busy"));
        }
        match name {
            "profile" => self.switch(value, confirmed),
            "session" => self.resume(value),
            _ => {
                let count = value.parse().map_err(|_| Error::new("InvalidArgument"))?;
                self.rewind(count)
            }
        }
    }
    /// Builds the choices with the shared front end, not a second native picker.
    fn choices(&mut self, name: &str) -> Result<Vec<Item>> {
        let client = self.worker.as_ref().map(Worker::owner);
        view::choices(
            &mut self.cfg,
            self.config_path,
            self.sessions,
            &self.path,
            client.as_ref(),
            name,
        )
    }
    /// Returns the wire the next request goes to: the newest frame's, unless a whole frame of
    /// the config is still to be recorded, or there is none yet.
    fn sending_wire(&self) -> Result<Wire> {
        if self.reframe.whole || !self.path.exists() {
            return Ok(self.cfg.profile.wire);
        }
        let frame = self.worker()?.frame()?;
        Ok(frame.map_or(self.cfg.profile.wire, |frame| frame.wire))
    }
    fn set_effort(&mut self, value: &str) -> Result<()> {
        let effort = Effort::parse(value)
            .ok_or_else(|| lh_config::settings::invalid_effort(self.cfg.efforts()))?;
        // The wire that sends the effort must take it, whatever the config
        // now says.
        let wire = self.sending_wire()?;
        if !wire.efforts().contains(&effort) {
            return Err(lh_config::settings::invalid_effort(wire.efforts()));
        }
        let mut next = self.cfg.clone();
        next.set_effort(effort)?;
        let change = Reframe {
            effort: Some(effort),
            ..Reframe::default()
        };
        let cache = self.change(&change);
        self.use_config(next);
        self.reframe.effort = Some(effort);
        self.settle();
        self.state
            .said(&noted(format!("effort {}", effort.label()), cache));
        Ok(())
    }
    /// Names the session. A name is a setting, so a rename changes no conversation, and before
    /// the session exists it waits for the first turn.
    fn set_name(&mut self, name: Option<&str>) -> Result<()> {
        if let Some(name) = name
            && !lh_core::text::valid_label(name)
        {
            return Err(Error::new("InvalidName"));
        }
        self.name = name.map(str::to_owned);
        self.settings_dirty = true;
        self.state.meta.name = self.name.clone();
        self.settle();
        let note = match name {
            Some(name) => format!("name {name}"),
            None => "name cleared".into(),
        };
        self.state.said(&note);
        Ok(())
    }
    fn settings(&self) -> Settings {
        view::settings(&self.cfg, self.name.clone(), self.launcher.clone())
    }
    /// Records the settings the user changed here, if any, and the frame when the user
    /// changed what the model sees; another view's changes in the log stay. A running
    /// turn records them as it ends; a session not yet created records them with its
    /// first turn. A log that refuses them still runs the command, and the status line
    /// says why.
    fn settle(&mut self) {
        if !self.settings_dirty && !self.reframe.pending() {
            return;
        }
        let settings = self.settings();
        if !settings.differs(self.settled.as_ref()) && !self.reframe.pending() {
            self.settings_dirty = false;
            return;
        }
        let busy = self.working();
        // A whole frame is an idle-only explicit operation; preserve its staged intent
        // rather than defer it behind accepted work.
        if busy && (self.reframe.whole || self.reframe.instructions.is_some()) {
            return;
        }
        if !busy && !self.path.exists() {
            return;
        }
        let result = self.worker().and_then(|worker| {
            view::synchronize(
                &worker.owner(),
                &self.cfg,
                self.settled.as_ref(),
                &settings,
                Some(worker.seen()),
                busy,
                self.reframe.clone(),
            )
        });
        match result {
            Ok(written) => {
                (self.settled, self.reframe) = (Some(settings), Reframe::default());
                self.settings_dirty = false;
                if let Some(written) = written {
                    self.wrote(written);
                }
            }
            Err(error) => self.state.fail(&error),
        }
    }
    /// A target frame is previewed by the resident owner, not a client History.
    fn projection(&self, cfg: &Config, reframe: &Reframe) -> Result<lh_core::projection::Preview> {
        let client = self.worker()?.owner();
        let (_, preview) = client.retry(|facts| {
            client.frame(facts.revision).then(|old| {
                let frame = reframe.frame(cfg, facts.used_mcp, facts.used_agent, old);
                let cost = cfg.profile.rates(&frame.model);
                client.preview(frame, cost, &cfg.profile.media)
            })
        })?;
        preview.closed("SessionChanged")
    }
    fn cache(&self, cfg: &Config) -> Option<String> {
        if !self.path.join(session::LOG).exists() {
            return None;
        }
        match self.projection(
            cfg,
            &Reframe {
                whole: true,
                ..Reframe::default()
            },
        ) {
            Ok(preview) => preview.note(),
            Err(error) => Some(format!("cannot send: {}", error.name())),
        }
    }
    fn change(&self, reframe: &Reframe) -> Option<String> {
        if !self.path.join(session::LOG).exists() {
            return None;
        }
        match self.projection(&self.cfg, reframe) {
            Ok(preview) => preview.change,
            Err(error) => Some(format!("cannot send: {}", error.name())),
        }
    }
    /// The runtime went away: what it ran is its own, and the turn on screen ends here. The
    /// draft and the returned input stay; a new runtime follows.
    fn lost(&mut self, error: &Error) {
        self.state.view.invalidate_presentation();
        self.state.asking.clear();
        self.asked.clear();
        let seen = self.worker.take().map_or(0, |worker| worker.seen());
        self.state
            .note(&format!("the runtime went away ({})", error.name()));
        self.state.end_turn();
        self.state.message = "runtime lost \u{b7} reconnecting".into();
        self.detached = Some((seen, Clock::default().now()));
    }
    /// Attaches to a new runtime once a lost one is due another try: now, then once a second
    /// while none answers. It is true once attached.
    fn reconnect(&mut self) -> bool {
        let Some((seen, due)) = self.detached else {
            return false;
        };
        let real = Clock::default();
        if real.now() < due {
            return false;
        }
        let connected = Worker::connect(
            &self.cfg,
            &self.path,
            self.sessions,
            Some(seen),
            None,
            self.clock.clone(),
            self.wake.clone(),
        );
        match connected {
            Ok(worker) => {
                self.worker = Some(worker);
                self.detached = None;
                self.state.message = "runtime reconnected".into();
                self.settle();
                true
            }
            Err(_) => {
                self.detached = Some((seen, real.now() + RETRY));
                false
            }
        }
    }
    /// Returns how long the loop sleeps when no key, worker or resize wakes it: until
    /// the spinner's next step while a turn shows its time, a little while another
    /// process's turn is followed or a lost runtime is due another try, else until
    /// something happens.
    fn sleep(&self) -> Option<Duration> {
        let spin = (self.state.agents.iter().any(|agent| agent.busy))
            .then_some(lh_front::state::SPIN)
            .or_else(|| self.state.step());
        let follow = self.state.following.then_some(FOLLOW);
        let retry =
            (self.detached).map(|(_, due)| due.saturating_duration_since(Clock::default().now()));
        [spin, follow, retry].into_iter().flatten().min()
    }
    fn released(&mut self) -> bool {
        if self.state.following
            && self.worker.as_ref().is_some_and(|worker| {
                !worker.running() && worker.owner().activity().is_ok_and(|busy| !busy)
            })
        {
            self.state.end_turn();
            return true;
        }
        false
    }
    /// This view's owner command wrote `range`, with nothing unread before it: the rendered
    /// boundary may advance only across this exact interval.
    fn wrote(&mut self, range: std::ops::Range<u64>) {
        let Some(worker) = &self.worker else {
            return;
        };
        if worker.seen() == range.start && range.end > range.start {
            worker.rendered(Some(range.end));
        }
        // Release this view's in-flight watch so the prompt renders.
        worker.wake();
    }
    /// Reads the log whole again, because it no longer goes on from what was read or it
    /// began elsewhere. One that cannot be read is noted once, and the length read so
    /// far kept, so a prompt is still checked against it.
    fn reload(&mut self) -> bool {
        self.reload_view(true)
    }
    fn reload_view(&mut self, changed: bool) -> bool {
        let loaded = (|| {
            let client = self.worker()?.owner();
            let lh_core::projection::Start { head, facts } = client.seed().settled()?;
            let (_, frame) = client.retry(|facts| client.frame(facts.revision))?;
            let frame = match frame {
                lh_core::projection::Answer::Done(frame) => frame,
                // The window moved again between the two asks: the rows are
                // still read whole, and only the frame is left to the editor
                // that opens later. A refusal is not a failed reload.
                lh_core::projection::Answer::Stale(_) => None,
                lh_core::projection::Answer::Fatal(error) => return Err(error),
            };
            let end = self.state.replay_owner(&client, head, facts.started_ms)?;
            Ok((facts, frame, end))
        })();
        match loaded {
            Ok((facts, frame, end)) => {
                self.header_launcher = facts.header.as_ref().map(|h| h.shell.clone());
                if changed && end > 0 {
                    self.state.note("the log changed; shown again");
                }
                self.lost = false;
                if !(self.working() && self.settled.is_some())
                    && let Some(settings) = facts.settings
                {
                    self.adopt_settings(settings);
                }
                if let Some(frame) = frame {
                    self.take_frame(&frame);
                }
                if let Some(worker) = &mut self.worker {
                    worker.replayed(facts.revision, end);
                }
                true
            }
            Err(error) => {
                let changed = !self.lost;
                if changed {
                    self.state.fail(&error);
                    self.state.note("the log can no longer be followed");
                }
                self.lost = true;
                changed
            }
        }
    }
    /// Takes the settings another view recorded: its name, profile, and effort. One
    /// this view cannot take is noted, and its own kept but not recorded: the user did
    /// not change it.
    fn adopt_settings(&mut self, settings: Settings) {
        if !settings.differs(self.settled.as_ref()) {
            return;
        }
        let notes = view::follow(
            &mut self.cfg,
            self.config_path,
            &mut self.name,
            &mut self.launcher,
            &mut self.settled,
            settings,
        );
        Self::bound(&mut self.state, &self.cfg);
        for note in notes {
            self.state.said(&note);
        }
        (self.state.meta, self.state.host) = self.meta();
    }
    /// Takes the instructions of a frame another view recorded: ones it edited with ctrl-g are
    /// this session's here too, so a turn here does not call them a config change.
    fn take_frame(&mut self, frame: &Frame) {
        let own = Config::load(self.config_path, Some(&self.cfg.name));
        let own = own.map(|cfg| cfg.prompts.instructions.clone());
        self.instructions = match own {
            Ok(own) if own == frame.instructions => None,
            _ => Some(frame.instructions.clone()),
        };
        (self.cfg.prompts.instructions).clone_from(&frame.instructions);
    }
    /// Drops the last `count` prompts and what followed them, as an edit like ctrl-g's does.
    /// The first of them returns to the prompt.
    fn rewind(&mut self, count: usize) -> Result<()> {
        let worker = self.worker()?;
        let (written, prompt) = worker.owner().rewind(worker.seen(), count)?;
        self.wrote(written.clone());
        self.reload();
        if self.lost {
            return Err(Error::new("SessionChanged"));
        }
        if let Some(worker) = &self.worker {
            worker.rendered(Some(written.end));
        }
        self.state.rewound(count, prompt);
        Ok(())
    }
    /// Returns the configuration `/profile name` makes: the profile read anew, in this
    /// directory, at this effort where it offers it, and the effort it drops, if any.
    fn next(&self, name: &str) -> Result<(Config, Option<Effort>)> {
        view::profile(&self.cfg, self.config_path, name)
    }
    /// Re-reads the configuration and adopts a profile, the current one too: its whole
    /// frame is recorded, so where requests go and what the model sees follow it. The
    /// session keeps its shell, and a switch that costs something asks first unless
    /// `confirmed`.
    fn switch(&mut self, name: &str, confirmed: bool) -> Result<()> {
        let (mut next, dropped) = self.next(name)?;
        next.auto = self.cfg.auto;
        // Everything that can fail comes before anything changes.
        let cache = self.cache(&next);
        if let Some(cost) = cache.as_ref().filter(|_| !confirmed) {
            let question = format!("profile {}: {cost}", next.name);
            let command = Command {
                name: "profile",
                arg: Some(name.into()),
            };
            self.state.local.confirm(question, command);
            return Ok(());
        }
        if let Some(effort) = dropped {
            let label = effort.label();
            self.state
                .said(&format!("effort {label} not offered by {}", next.name));
        }
        self.state
            .said(&noted(format!("profile {}", next.name), cache));
        if (self.instructions.as_ref()).is_some_and(|edited| *edited != next.prompts.instructions) {
            self.state
                .said("the instructions edited with ctrl-g give way to the config's");
        }
        let whole = Reframe {
            whole: true,
            ..Reframe::default()
        };
        self.state.keys = next.ui.keys.clone();
        self.settings_dirty = true;
        (self.cfg, self.reframe, self.instructions) = (next, whole, None);
        self.settle();
        Ok(())
    }
    /// Opens the session at `path` with `cfg`, named `name` if given. A recorded
    /// session keeps its own shell; a missing one starts with `cfg`'s, else with what
    /// the profile's `shell` prints. A failure changes nothing.
    fn open(&mut self, mut cfg: Config, path: PathBuf, name: Option<String>) -> Result<()> {
        view::start(&mut cfg, &path, &self.clock)?;
        let opened = self.prepare(cfg, path, name)?;
        let worker = Worker::attached(
            opened.client.clone(),
            &opened.path,
            self.sessions,
            Some(opened.seen),
            self.clock.clone(),
            self.wake.clone(),
        )?;
        self.detached = None;
        self.worker = Some(worker);
        self.adopt(opened);
        self.settle();
        Ok(())
    }
    /// Runs the checks and reads of `open`; nothing is written.
    fn prepare(&self, cfg: Config, path: PathBuf, name: Option<String>) -> Result<Opened> {
        let view::Prepared {
            client,
            head,
            facts,
            existing,
        } = view::open(
            &cfg,
            &path,
            self.sessions,
            name.as_deref(),
            self.clock.clone(),
            START,
        )?;
        let mut meta = self.state.meta.clone();
        meta.cost = cfg.profile.cost.is_some();
        let mut staged = State::new(meta, Host::default(), self.clock.clone());
        staged.core.window = self.state.core.budget();
        let seen = staged.replay_owner(&client, head, facts.started_ms)?;
        let core = staged.view.core;
        Ok(Opened {
            cfg,
            path,
            existing,
            facts,
            core,
            client,
            seen,
            name,
        })
    }
    fn adopt(&mut self, opened: Opened) {
        let Opened {
            mut cfg,
            path,
            existing,
            facts,
            mut core,
            client: _,
            seen,
            name,
        } = opened;
        // The status line and every turn keep this process's `--auto`; a session opened later was
        // read from a file that has no such field.
        cfg.auto = self.cfg.auto;
        let recorded = facts.settings.as_ref();
        let profile = cfg.name.clone();
        self.name = name.or_else(|| recorded?.name.clone());
        self.launcher = recorded.and_then(|recorded| recorded.shell.clone());
        self.header_launcher = facts.header.as_ref().map(|header| header.shell.clone());
        // Opening changes neither the profile nor the frame, even where the config no longer has
        // the profile the session used last.
        self.settled = recorded.map(|recorded| Settings {
            profile: cfg.name.clone(),
            effort: cfg.effort,
            ..recorded.clone()
        });
        self.settings_dirty = true;
        (self.reframe, self.instructions) = (Reframe::default(), None);
        self.state.select();
        let draft = std::mem::take(&mut self.state.core.prompt.text);
        let cursor = self.state.core.prompt.cursor;
        core.rebase(&self.state.core);
        self.state.core = core;
        self.state.core.prompt.set(draft);
        self.state.core.prompt.cursor = cursor;
        self.state.local.wrap_width = 0;
        (self.cfg, self.path) = (cfg, path);
        let cfg = self.cfg.clone();
        Self::bound(&mut self.state, &cfg);
        (self.state.meta, self.state.host) = self.meta();
        self.state
            .view
            .core
            .banner(&mut self.state.view.local, &state::PROGRAM);
        if let Some(gone) = recorded.filter(|recorded| recorded.profile != profile) {
            let profile = &gone.profile;
            self.state.note(&format!(
                "profile {profile} is not in the config: the session keeps its frame \
                 until `/profile NAME` applies one"
            ));
        }
        self.state.children = lh_core::usage::UsageTotal {
            unpriced: facts.children > 0,
            ..lh_core::usage::UsageTotal::default()
        };
        // What the replay showed is read: the reader goes on from here, and nothing this view has
        // shown counts as unseen.
        if let Some(worker) = &self.worker {
            worker.rendered(Some(seen));
        }
        self.completed = facts.completed;
        if existing && let Some(observed) = self.completed {
            session::list::checked(&self.path, observed);
        }
        // The first open already printed this on stdout as the startup line; a later one is a note,
        // since the UI owns the screen by then.
        if std::mem::replace(&mut self.opened, true) {
            let new = if existing { "" } else { "new " };
            (self.state).said(&format!(
                "{new}session {}",
                session::id::id(self.sessions, &self.path)
            ));
        }
    }
    /// Starts a session here, optionally named, with this profile read anew and this session's
    /// shell. Nothing is written yet, so the name waits for the first turn, like `/name` before
    /// one.
    fn new_session(&mut self, name: Option<String>) -> Result<()> {
        if name
            .as_deref()
            .is_some_and(|name| !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidName"));
        }
        let (mut cfg, _) = self.next(&self.cfg.name)?;
        cfg.shell = self.launcher_in_effect();
        self.open(cfg, session::fresh(self.sessions)?, name)
    }
    /// Runs `/archive` and `/delete`: they end this session and its child sessions, then start
    /// a new one. Archive hides them and keeps every file, so nothing a model wrote is lost;
    /// delete removes them, so it asks first. A session with no log has nothing to end, and
    /// one outside the sessions root is the user's own directory, which lh leaves alone.
    fn retire(&mut self, delete: bool, confirmed: bool) -> Result<()> {
        let busy = self.worker.as_ref().map_or_else(
            || Ok(session::locked(&self.path)),
            |worker| worker.owner().activity(),
        )?;
        if busy {
            return Err(Error::new("Busy"));
        }
        let verb = if delete { "delete" } else { "archive" };
        if !self.path.exists() {
            self.state
                .said(&format!("nothing to {verb}: this session has no log"));
            return Ok(());
        }
        if !session::id::under_root(self.sessions, &self.path) {
            self.state.said(&format!(
                "not {verb}d: this session is outside the sessions root"
            ));
            return Ok(());
        }
        let path = self.path.clone();
        let id = session::id::id(self.sessions, &path);
        // Archive keeps every file, so it goes at once; delete asks first.
        if delete && !confirmed {
            let question = match session::children(&path).len() {
                0 => format!("delete session {id}: its files are gone"),
                n => format!(
                    "delete session {id} and {}: their files are gone",
                    plural(n, "child session")
                ),
            };
            let command = Command {
                name: "delete",
                arg: None,
            };
            self.state.local.confirm(question, command);
            return Ok(());
        }
        // The next session stands up first: the view is never between sessions. Archive marks
        // the old session and its children removed, so the picker leaves them out and their
        // files stay; delete removes them.
        self.new_session(None)?;
        let done = match delete {
            false => {
                session::removed_by(&path)?;
                format!("archived session {id}: its files stay")
            }
            true => {
                session::deleted_by(self.sessions, &path)?;
                format!("deleted session {id}: its files are gone")
            }
        };
        self.state.said(&done);
        Ok(())
    }
    /// Opens the session after this one, or before it, among those that run or finished unseen:
    /// Ctrl-Left and Ctrl-Right walk them, and the list wraps. A view of no such session starts
    /// at the first, or the last.
    fn step(&mut self, back: bool) -> Result<()> {
        let items = self.choices("session")?;
        let open: Vec<usize> = (items.iter().enumerate())
            .filter(|(_, item)| item.running || item.done)
            .map(|(at, _)| at)
            .collect();
        if open.is_empty() {
            self.state
                .said("no other session runs or waits: nothing to step to");
            return Ok(());
        }
        let here = items.iter().position(|item| item.current);
        let Some(target) = stepped(&open, here, back) else {
            self.state
                .said("that is the only session that runs or waits");
            return Ok(());
        };
        self.resume(&items[target].value)
    }
    /// Opens the session with id `arg`, as typed in any case.
    fn resume(&mut self, arg: &str) -> Result<()> {
        let path = session::id::locate(self.sessions, arg)?;
        let cfg = view::resume(
            self.config_path,
            &path,
            self.sessions,
            None,
            false,
            self.clock.clone(),
            START,
        )?;
        let (cfg, inspection) =
            cfg.ok_or_else(|| Error::new(Error::UNKNOWN_SESSION).path(&path))?;
        let opened = self.open(cfg, path, None);
        drop(inspection);
        opened
    }
    /// Edits the conversation and the prompt in `$VISUAL` or `$EDITOR`. During a turn it edits
    /// only the prompt, since the conversation belongs to the turn, and failures show in the
    /// status line.
    fn edit(&mut self, term: &mut Terminal) {
        let result = if self.working() {
            let text = self.state.prompt.text.clone();
            (self.edit_text(term, &text, lh_front::prompt::INPUT_LIMIT))
                .map(|text| self.state.edited(text))
        } else {
            self.edit_conversation(term)
        };
        if let Err(error) = result {
            self.state.fail(&error);
        }
    }
    /// A release ends the selection a drag made: what it covered is on the terminal's clipboard,
    /// and the frame draws none of it reversed.
    fn copy(&mut self, term: &Terminal) {
        let Some(selection) = self.state.local.released() else {
            return;
        };
        let Some(text) = term.selected(&selection, &self.state) else {
            return;
        };
        match term.copy(&text, self.state.host.tmux) {
            Err(error) => self.state.fail(&error),
            Ok(()) => self.state.message = "copied".into(),
        }
    }
    fn transcript(&mut self, term: &mut Terminal) -> Result<()> {
        use std::io::Write as _;
        let owner = self.worker()?.owner();
        let facts = owner.facts().settled()?;
        let file = Temp::new("")?;
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&file.0)?;
        for index in 0..facts.messages {
            let message = match owner.message(facts.revision, index) {
                lh_core::projection::Answer::Done(message) => message,
                lh_core::projection::Answer::Stale(_) => {
                    return Err(Error::new("SessionChanged"));
                }
                lh_core::projection::Answer::Fatal(error) => return Err(error),
            };
            // Editor rendering is inert and preserves message roles, calls and attachments. One
            // bounded message is held at a time.
            for line in edit::render(&[message], "").lines() {
                writeln!(output, "{}", line::safe(line))?;
            }
        }
        output.flush()?;
        drop(output);
        let pager = program(&["PAGER"], "less");
        self.lend(term, &pager, &file.0, "PagerFailed")
    }
    /// Shows the file a call wrote in the reader's pager: the output never joins the transcript, so
    /// the row that names it is the way to it.
    fn view(&mut self, name: &str, term: &mut Terminal) {
        let path = match file::Directory::open(&self.path) {
            Ok(dir) => dir.path().join(name),
            Err(error) => return self.state.fail(&error),
        };
        if !path.is_file() {
            return self.state.said("that call wrote no output");
        }
        let pager = program(&["PAGER"], "less");
        if let Err(error) = self.lend(term, &pager, &path, "PagerFailed") {
            self.state.fail(&error);
        }
    }
    /// Shows `text` in the reader's pager through a private file: the whole call a question waits
    /// on, when the strip could not hold it.
    fn page(&mut self, text: &str, term: &mut Terminal) {
        let pager = program(&["PAGER"], "less");
        let shown =
            Temp::new(text).and_then(|file| self.lend(term, &pager, &file.0, "PagerFailed"));
        if let Err(error) = shown {
            self.state.fail(&error);
        }
    }
    /// Previews an already-committed editor save without constructing a second fold.
    fn edited_preview(
        &mut self,
        client: &lh_host::client::Client,
        prior: Option<&Frame>,
        instructions: bool,
    ) -> Result<Option<String>> {
        let (_, preview) = client.retry(|facts| {
            client.frame(facts.revision).then(|frame| {
                let Some(frame) = frame else {
                    return lh_core::projection::Answer::Done(None);
                };
                let cost = self.cfg.profile.rates(&frame.model);
                client
                    .preview(frame.clone(), cost, &self.cfg.profile.media)
                    .then(move |preview| lh_core::projection::Answer::Done(Some((frame, preview))))
            })
        })?;
        let Some((frame, preview)) = preview.closed("SessionChanged")? else {
            return Ok(None);
        };
        self.state.unsent(preview.unsent);
        Ok(if instructions && prior.is_some_and(|old| old != &frame) {
            // An edit invalidates the old context size: only the owner's preview gives
            // current economics. Never import the engine or reuse a pre-edit token
            // estimate in this terminal adapter.
            Some(
                preview
                    .note()
                    .unwrap_or_else(|| "re-reads the conversation, size unknown".into()),
            )
        } else {
            None
        })
    }
    /// Reopens the text with the problem on top until it reads back. Text without blocks, or
    /// unchanged since the problem, is discarded.
    fn edit_conversation(&mut self, term: &mut Terminal) -> Result<()> {
        // A session with no log yet holds the system message and nothing else: the rules this turn
        // would send stand in for it, so a chat can be framed before its first prompt.
        let client = self.worker()?.owner();
        let (facts, opened) = client.retry(|facts| {
            client.frame(facts.revision).then(|prior| {
                client
                    .conversation(facts)
                    .then(move |messages| lh_core::projection::Answer::Done((prior, messages)))
            })
        })?;
        let (prior, mut messages) = opened.closed("SessionChanged")?;
        let fresh = messages.is_empty();
        if fresh {
            messages.push(lh_core::conversation::Message::text(
                lh_core::conversation::Role::System,
                self.cfg.prompts.instructions.clone(),
            ));
        }
        let messages = &messages;
        let mut text = edit::render(messages, &self.state.prompt.text);
        let mut previous = None;
        loop {
            if text.len() > edit::LIMIT {
                return Err(Error::new("EditorLimit"));
            }
            let back = self.edit_text(term, &text, edit::LIMIT)?;
            let body = edit::body(&back).map(str::to_owned);
            let Some(body) = body.filter(|body| previous.as_ref() != Some(body)) else {
                self.state.said("edit discarded");
                return Ok(());
            };
            let (cwd, kinds) = (&self.state.host.cwd, &self.cfg.profile.media);
            let mut add = |path: &str| attach(path, cwd, kinds, &self.path);
            let parsed = edit::parse(&back, messages, &mut add);
            let applied = parsed.and_then(|mut edit| {
                if fresh {
                    if edit.entries.is_some() {
                        return Err("a chat with no messages cannot take one: write its system block, then send the first prompt".to_owned());
                    }
                    return Ok((edit, None));
                }
                if edit.entries.is_none() && edit.instructions.is_none() { return Ok((edit, None)); }
                client.edit(&facts, edit.entries.take(), edit.instructions.clone())
                    .map(|written| (edit, Some(written))).map_err(|error| error.name().to_owned())
            });
            match applied {
                Ok((edit, edited)) => {
                    if let Some(written) = &edited {
                        self.wrote(written.clone());
                        self.state.usage.last = None;
                        // The editor replaced the conversation: show what it kept, not the rows it
                        // removed.
                        self.reload();
                    }
                    // Existing conversation AND instructions were saved by the
                    // single checked owner Edit. Only a fresh chat stages them
                    // for its first turn; never follow a save with another
                    // Frame.
                    let mut cache = None;
                    if let Some(instructions) = edit.instructions.clone() {
                        self.cfg.prompts.instructions.clone_from(&instructions);
                        self.instructions = Some(instructions.clone());
                        if fresh {
                            self.reframe.instructions = Some(instructions);
                        } else {
                            self.reframe.instructions = None;
                        }
                    }
                    if edited.is_some() || edit.instructions.is_some() {
                        let counts = [
                            (edit.changed, "changed"),
                            (edit.added, "added"),
                            (edit.removed, "removed"),
                        ];
                        let counts: Vec<String> = (counts.iter())
                            .filter(|(count, _)| *count > 0)
                            .map(|(count, what)| format!("{count} {what}"))
                            .collect();
                        let note = match counts.is_empty() {
                            true => "edited".into(),
                            false => format!("edited: {}", counts.join(", ")),
                        };
                        match self.edited_preview(
                            &client,
                            prior.as_ref(),
                            edit.instructions.is_some(),
                        ) {
                            Ok(change) => cache = change,
                            Err(error) => self.state.fail(&error),
                        }
                        self.state.said(&noted(note, cache));
                    }
                    self.state.edited(edit.prompt);
                    // Keys typed while the editor had the terminal belong to it, not to the screen
                    // it came back to.
                    term.keys.drain()?;
                    term.keys.resume();
                    return Ok(());
                }
                Err(error) => {
                    text = format!("error: {error}\n\n{body}");
                    previous = Some(body);
                }
            }
        }
    }
    /// Hands the terminal to `program FILE`. A running turn goes on: its events are taken as they
    /// come, until one needs the terminal.
    fn lend(
        &mut self,
        term: &mut Terminal,
        program: &str,
        path: &Path,
        failed: &'static str,
    ) -> Result<()> {
        // A lent screen no longer presents any consent capability.
        self.state.view.invalidate_presentation();
        let mut fault = None;
        let result = term.lend(program, path, failed, || {
            fault.is_none()
                && self
                    .follow_lent()
                    .map_err(|error| fault = Some(error))
                    .unwrap_or(false)
        });
        self.state.local.repaint();
        if let Some(error) = fault {
            return Err(error);
        }
        // The program had the screen: read the log again, so the next draw writes the transcript
        // back from the top instead of leaving the program's own rows there.
        self.relaid()?;
        result
    }
    /// Edits `text` through a private file.
    fn edit_text(&mut self, term: &mut Terminal, text: &str, limit: usize) -> Result<String> {
        let file = Temp::new(text)?;
        let editor = program(&["VISUAL", "EDITOR"], "vi");
        self.lend(term, &editor, &file.0, "EditorFailed")?;
        lh_host::file::read(&file.0, limit)
    }
    /// Sets the shell this session's commands run through from now on, one word per line. Bare
    /// `/shell` puts the one in effect in the prompt, to change and send.
    fn shell(&mut self, text: Option<&str>) -> Result<()> {
        let Some(text) = text else {
            let current = self
                .launcher_in_effect()
                .ok_or(Error::new("ShellMissing"))?;
            self.state
                .prompt
                .replace(format!("/shell\n{}", current.text()));
            return Ok(());
        };
        let next = Argv::read(text)?;
        self.launcher = Some(next.clone());
        self.settings_dirty = true;
        if self.header_launcher.is_none() {
            // No header yet, so no record to append to: the runtime holds the shell until the
            // header the first turn writes takes it.
            self.cfg.shell = Some(next.clone());
            let mut base = self.settings();
            base.shell = None;
            let settled = self.settings();
            let result = self
                .worker()
                .and_then(|worker| worker.settle(Some(&base), &settled, self.reframe.effort));
            match result {
                Ok(()) => self.settled = Some(settled),
                Err(error) => self.state.fail(&error),
            }
        }
        self.settle();
        self.state.said(&format!("shell {}", next.line()));
        Ok(())
    }
    /// Returns the shell this session's commands run through: the one recorded here or by another
    /// view, else the header's, else the one it starts with.
    fn launcher_in_effect(&self) -> Option<Argv> {
        view::launcher(
            &self.cfg,
            self.launcher.as_ref(),
            self.header_launcher.as_ref(),
        )
        .cloned()
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
mod tests {
    // What commands and turns do to the session, without a terminal: keys go through `State` and
    // `act` as they do on screen.
    use super::*;
    use lh_core::conversation::{Message, Role};
    use lh_host::client::Inspection;
    use lh_testkit::{Captured, HANG, Peer, TempDir, call, events, records, response, tempdir};
    use lh_testkit::{until, until_closed};
    use serde_json::{Value, json};
    use std::{fs, io::Write, sync::mpsc};

    #[test]
    fn stepping_takes_the_next_or_the_previous_open_session_and_wraps() {
        // Rows 1 and 3 of the list run or finished unseen. From one of the others the step starts
        // at the first or the last, never at itself.
        let (on, off) = ([1, 3], [1]);
        let cases = [
            (&on[..], Some(1), false, Some(3)),
            (&on, Some(1), true, Some(3)),
            (&on, Some(3), true, Some(1)),
            (&on, Some(3), false, Some(1)),
            (&on, None, false, Some(1)),
            (&on, None, true, Some(3)),
            (&on, Some(0), false, Some(1)),
            // Nothing else runs or waits.
            (&off, Some(1), false, None),
            (&off, Some(1), true, None),
            (&off, None, false, Some(1)),
        ];
        for (open, here, back, next) in cases {
            assert_eq!(stepped(open, here, back), next, "{open:?} {here:?} {back}");
        }
    }

    fn png() -> Vec<u8> {
        let chunk = |kind: &[u8], data: &[u8]| {
            [&(data.len() as u32).to_be_bytes()[..], kind, data, &[0; 4]].concat()
        };
        let ihdr = chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
        let rest = [chunk(b"IDAT", b"x"), chunk(b"IEND", b"")].concat();
        [&b"\x89PNG\r\n\x1a\n"[..], &ihdr, &rest].concat()
    }
    #[test]
    fn an_added_file_is_read_from_the_working_directory_and_stored() {
        use lh_core::media::{KINDS, Kind};
        let tmp = tempdir();
        let (cwd, session) = (tmp.path().join("work"), tmp.path().join("session"));
        for dir in [&cwd, &session] {
            lh_host::file::create_dir(dir).unwrap();
        }
        fs::write(cwd.join("shot.png"), png()).unwrap();
        let media = attach("shot.png", &cwd, &KINDS, &session).unwrap();
        assert_eq!((media.name.as_deref(), media.width), (Some("shot.png"), 2));
        assert_eq!(fs::read(session.join(media.file())).unwrap(), png());
        let none = "this profile takes no files: its `media` is empty";
        let jpeg = "shot.png is PNG; this model takes JPEG: convert it";
        let cases: [(&str, &[Kind], &str); 3] = [
            ("gone.png", &KINDS, "gone.png: FileNotFound"),
            ("shot.png", &[], none),
            ("shot.png", &[Kind::Jpeg], jpeg),
        ];
        for (path, kinds, why) in cases {
            assert_eq!(attach(path, &cwd, kinds, &session).unwrap_err(), why);
        }
    }

    fn reply(text: &str, command: Option<&str>, usage: Value) -> Vec<u8> {
        let mut delta = json!({ "content": text });
        if let Some(command) = command {
            delta["tool_calls"] = json!([call(0, "call-0", command)]);
        }
        let reason = ["stop", "tool_calls"][usize::from(command.is_some())];
        let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
        let usage = json!({"choices":[],"usage":usage});
        response(&(events(&[choice, usage]) + "data: [DONE]\n\n"))
    }
    fn text(text: &str) -> Vec<u8> {
        let usage = json!({"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100});
        reply(text, None, usage)
    }
    fn calls(command: &str) -> Vec<u8> {
        let usage = json!({"prompt_tokens":1,"completion_tokens":1});
        reply("", Some(command), usage)
    }
    /// A peer that answers `replies` in order, but at request `at` first says it came, then waits:
    /// for a go, or, if its reply is empty, until the client gives up on it.
    fn held(replies: Vec<Vec<u8>>, at: usize) -> (Peer, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let ((arrived, arrivals), (go, gate)) = (mpsc::channel(), mpsc::channel::<()>());
        let peer = Peer::serve(replies.len(), move |n, stream| {
            if n == at {
                arrived.send(()).unwrap();
                if replies[n].is_empty() {
                    return until_closed(stream, || {});
                }
                gate.recv_timeout(HANG).unwrap();
            }
            let _ = stream.write_all(&replies[n]);
        });
        (peer, arrivals, go)
    }
    fn resume(config: &Path, path: &Path, sessions: &Path) -> (Config, Inspection) {
        let clock = Clock::test(None);
        let resumed = view::resume(config, path, sessions, None, false, clock, START);
        resumed.unwrap().unwrap()
    }
    fn config_in(root: &Path, url: &str, extra: Value) -> (PathBuf, PathBuf) {
        let endpoint = format!("{url}/model");
        let rates = json!({"input_usd_per_million": 2.0, "output_usd_per_million": 10.0});
        let mut file = json!({"default": "fixture", "allow_http": true, "profiles": {
            "fixture": {"endpoint": endpoint, "model": "fixture", "reasoning_effort": "high",
                "reasoning_efforts": ["default", "low", "high"]},
            "other": {"endpoint": endpoint, "model": "other", "cost": rates},
            "far": {"endpoint": format!("{url}/far"), "model": "far"}},
            "policy": {"shell": {"(pwd|true)( [^;&|<>$`()\n]*)?": "allow"}}});
        for (field, value) in extra.as_object().unwrap() {
            match field.as_str() {
                // Rules are a profile's own, so the fixture's go with it; a shell is every
                // profile's.
                "rules" => file["profiles"]["fixture"][field] = value.clone(),
                "shell" => {
                    for profile in file["profiles"].as_object_mut().unwrap().values_mut() {
                        profile[field] = value.clone();
                    }
                }
                _ => file[field] = value.clone(),
            }
        }
        lh_testkit::write(&root.join("config.json"), file);
        (root.join("config.json"), root.join("sessions"))
    }
    fn setup(url: &str, extra: Value) -> (TempDir, PathBuf, PathBuf) {
        let tmp = tempdir();
        let (config, sessions) = config_in(tmp.path(), url, extra);
        (tmp, config, sessions)
    }
    fn edit(config: &Path, change: impl FnOnce(&mut Value)) {
        let mut file: Value = serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
        change(&mut file);
        lh_testkit::write(config, file);
    }
    fn set(config: &Path, path: &str, value: Value) {
        let keys = path.split('.');
        edit(config, |file| {
            *keys.fold(&mut file["profiles"], |at, key| &mut at[key]) = value
        });
    }
    fn claude(config: &Path, url: &str) {
        edit(config, |file| {
            file["profiles"]["claude"] = json!({"endpoint": format!("{url}/claude"),
                "wire": "anthropic_messages", "model": "claude", "max_tokens": 64});
        });
    }
    fn body(request: &Captured) -> String {
        String::from_utf8_lossy(&request.body).into_owned()
    }
    fn sent(requests: &[Captured]) -> Vec<Value> {
        (requests.iter())
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }
    /// What each request sent at `pointer`, null where it sent nothing.
    fn each(requests: &[Captured], pointer: &str) -> Vec<Value> {
        let sent = sent(requests).into_iter();
        sent.map(|body| body.pointer(pointer).cloned().unwrap_or_default())
            .collect()
    }
    fn users<'a>(messages: impl IntoIterator<Item = &'a Value>) -> Vec<&'a str> {
        (messages.into_iter())
            .filter(|m| m["role"] == "user" && m["prompt"].is_null())
            .map(|m| m["content"].as_str().unwrap())
            .collect()
    }
    fn asked(requests: &[Captured], n: usize) -> Vec<String> {
        let request: Value = serde_json::from_slice(&requests[n].body).unwrap();
        let messages = request["messages"].as_array().unwrap();
        users(messages).into_iter().map(str::to_owned).collect()
    }
    fn log(session: &Path) -> Vec<Value> {
        records(&session.join("conversation.jsonl"))
    }
    fn logged(session: &Path) -> Vec<String> {
        let log = log(session);
        let messages = log.iter().map(|r| &r["message"]);
        users(messages).into_iter().map(str::to_owned).collect()
    }
    fn of(session: &Path, kind: &str, field: &str) -> Vec<Value> {
        let log = log(session).into_iter().filter(|r| r["type"] == kind);
        log.map(|r| r[field].clone()).collect()
    }
    fn last(session: &Path, kind: &str) -> Value {
        let mut log = log(session).into_iter();
        log.rfind(|r| r["type"] == kind).unwrap()
    }
    fn frame(session: &Path) -> Value {
        last(session, "frame")
    }
    fn settings(session: &Path) -> Value {
        last(session, "settings")
    }
    fn count(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }
    fn busy(session: &Path) -> bool {
        session::Session::existing(session).err().unwrap().name() == "SessionBusy"
    }
    /// Dates two sessions a day apart, oldest first, by their logs' mtime as listing reads them,
    /// not by the fixture clock, giving each one's date and size.
    fn dated(paths: [&Path; 2]) -> [(String, u64); 2] {
        let day = lh_host::clock::TEST_START_MS;
        [0, 1].map(|n| {
            let (log, ms) = (paths[n].join(session::LOG), day + n as u64 * 86_400_000);
            let file = fs::OpenOptions::new().write(true).open(&log).unwrap();
            file.set_modified(std::time::UNIX_EPOCH + Duration::from_millis(ms))
                .unwrap();
            (view::date(ms), fs::metadata(&log).unwrap().len())
        })
    }
    fn priced(ui: &Ui<'_>) -> bool {
        let pick = ui.state.local.pick.is_some();
        ui.state.view.core.status(200, pick).text().contains('$')
    }
    fn cut(log: &Path, len: u64) {
        let file = fs::OpenOptions::new().write(true).open(log);
        file.unwrap().set_len(len).unwrap();
    }
    impl<'a> Ui<'a> {
        fn test(
            config: &'a Path,
            sessions: &'a Path,
            path: Option<&Path>,
            name: Option<&str>,
        ) -> Self {
            let cfg = Config::load(config, None).unwrap();
            let mut ui = Ui::new(cfg.clone(), config, sessions, Clock::test(None)).unwrap();
            ui.state.local.width = 1000;
            let path = path.map_or_else(|| session::fresh(sessions).unwrap(), Path::to_owned);
            ui.open(cfg, path, name.map(str::to_owned)).unwrap();
            ui
        }
        fn key(&mut self, line: &str) {
            self.state.prompt.set(line.into());
            self.press(Code::Enter);
        }
        fn press(&mut self, code: Code) {
            let action = self.state.key(Key::new(code));
            assert!(!self.act(action, &mut terminal::tests::undrawn()).unwrap());
        }
        fn yes(&mut self) -> String {
            assert!(self.state.question().is_some(), "no question waits");
            self.press(Code::Char('y'));
            self.shown()
        }
        fn confirmed(&mut self, line: &str) -> String {
            assert_eq!(
                self.enter(line),
                "",
                "{line} asks before it changes anything"
            );
            self.yes()
        }
        /// `:command`'s list, closed again.
        fn list(&mut self, line: &str) -> Vec<String> {
            self.key(line);
            let rows = self.state.listed().expect("a list");
            self.press(Code::Esc);
            rows
        }
        /// `key`, then what it showed once the turn it started is over.
        fn enter(&mut self, line: &str) -> String {
            self.key(line);
            // The authority can go idle before its completion is rendered.
            self.idle();
            self.settled();
            self.shown()
        }
        fn idle(&mut self) {
            self.pump(|ui| (!ui.working() && ui.state.activity.is_none()).then_some(()));
        }
        fn write(&self, record: Record) {
            let owner = self.worker.as_ref().unwrap().owner();
            owner.fixture(vec![record]).unwrap();
        }
        fn rule(&self) -> String {
            let (limit, time) = (self.state.local.limit(), self.state.turn_time());
            self.state.view.core.top_rule(limit, time).text()
        }
        fn pinned(&self) -> bool {
            let pinned = self.state.pinned(20).rows;
            pinned.iter().any(|line| line.text().starts_with("» "))
        }
        /// Takes what the reader posts about a turn after its end: what the authority
        /// reports, its returned prompts and its warnings, is posted a poll later. Done
        /// once a whole fresh poll brings nothing.
        fn settled(&mut self) {
            assert!(until(|| !self.polled()), "the reader never went quiet");
        }
        /// Takes what the reader posted until a whole fresh poll brings nothing more, as
        /// the running UI does on each tick. It is true if it applied something about the
        /// log, or a turn another view ran let go.
        fn follow(&mut self) -> bool {
            let mut changed = false;
            let quiet = until(|| {
                let taken = self.taken;
                let applied = self.polled();
                changed |= self.taken != taken;
                changed |= self.released();
                !applied
            });
            assert!(quiet, "the reader never went quiet");
            changed
        }
        /// Takes what the reader posts until a poll that began after this call posted all
        /// it found: what was true at the call is then applied. It is true if anything was;
        /// with no reader, it is what waits.
        fn polled(&mut self) -> bool {
            let Some(worker) = &self.worker else {
                return self.drain(Some(&mut terminal::tests::undrawn())).unwrap();
            };
            let fresh = match worker.fresh() {
                Ok(fresh) => fresh,
                Err(error) => {
                    assert!(
                        matches!(error.name(), "InvalidJson" | "FileNotFound"),
                        "the reader wake failed: {error:?}"
                    );
                    // Source validation refused the wake before a fresh round
                    // could complete. Use the same one-time failed reload as
                    // the running UI, without advancing its rendered boundary.
                    let seen = worker.seen();
                    let changed = self.reload();
                    assert_eq!(self.worker.as_ref().unwrap().seen(), seen);
                    if changed {
                        self.took();
                    }
                    return changed;
                }
            };
            let mut applied = false;
            let came = until(|| {
                let done = self.worker.as_ref().is_none_or(|w| w.rounds() >= fresh);
                applied |= self.drain(Some(&mut terminal::tests::undrawn())).unwrap();
                done
            });
            assert!(came, "the reader stopped polling");
            applied
        }
        fn shown(&mut self) -> String {
            let lines = self.state.take().into_iter().map(|line| line.text() + "\n");
            lines.collect::<String>() + &std::mem::take(&mut self.state.message)
        }
        /// Clicks the transcript row that starts with `text` and answers the read it asks
        /// for through this view's owner, as the screen does.
        fn click(&mut self, text: &str) -> String {
            let rows = self.state.frame(1000, 40).rows;
            let row = (rows.iter().enumerate())
                .find(|(_, line)| line.text().starts_with(text))
                .map(|(row, _)| row)
                .unwrap_or_else(|| panic!("no row starts with {text:?}"));
            let action = self.state.row_click(row);
            assert!(action == crate::Action::Relay, "{action:?} for {text:?}");
            assert!(!self.act(action, &mut terminal::tests::undrawn()).unwrap());
            self.shown()
        }
        /// What it shows, taken as it comes, until `done` says the rows shown so far hold what is
        /// waited for: a wait on the rows themselves, bounded by `HANG` as `pump` is.
        fn shown_until(&mut self, mut done: impl FnMut(&str) -> bool) -> String {
            let mut shown = String::new();
            self.pump(|ui| {
                ui.follow();
                shown += &ui.shown();
                done(&shown).then_some(())
            });
            shown
        }
        /// Waits until it has read its log to its end, with no turn in flight: what another
        /// view does next is checked against that, and a view records its settings as
        /// another view's turn ends.
        fn read_to_end(&mut self) {
            let log = self.path.join("conversation.jsonl");
            self.pump(|ui| {
                let end = fs::metadata(&log).map_or(0, |meta| meta.len());
                (!ui.working() && ui.worker.as_ref().map_or(0, Worker::seen) >= end).then_some(())
            });
        }
        fn pump<T>(&mut self, mut done: impl FnMut(&mut Self) -> Option<T>) -> T {
            let mut value = None;
            let came = until(|| {
                self.drain(Some(&mut terminal::tests::undrawn())).unwrap();
                value = done(self);
                value.is_some()
            });
            assert!(
                came,
                "the turn never got there: working {} activity {:?} since {} following {}",
                self.working(),
                self.state.activity,
                self.state.since.is_some(),
                self.state.following
            );
            value.unwrap()
        }
    }

    #[test]
    fn a_released_worker_a_lost_runtime_and_a_finished_turn_clear_it() {
        let (_tmp, config, sessions) = setup("http://127.0.0.1:1", json!({}));
        let started = || lh_core::AuthorityEvent::Recorded {
            at: 1,
            record: lh_core::wire::Recorded::Started { at_ms: 0 },
        };
        let mut released = Ui::test(&config, &sessions, None, None);
        released.state.view.apply(started());
        assert!(released.state.state().turn.busy, "a live turn is busy");
        assert!(released.released(), "an idle owner releases the view");
        let shown = released.state.state();
        assert!(
            !shown.turn.busy
                && released.state.activity.is_none()
                && released.state.since.is_none()
                && !released.state.following
        );

        let mut lost = Ui::test(&config, &sessions, None, None);
        lost.state.view.apply(started());
        assert!(lost.state.state().turn.busy, "a live turn is busy");
        lost.lost(&Error::new("RuntimeLost"));
        let shown = lost.state.state();
        assert!(
            !shown.turn.busy
                && lost.state.activity.is_none()
                && lost.state.since.is_none()
                && !lost.state.following
        );

        let mut finished = Ui::test(&config, &sessions, None, None);
        finished.state.view.apply(started());
        assert!(finished.state.state().turn.busy, "a live turn is busy");
        let run = finished.worker.as_ref().and_then(Worker::live).unwrap_or(1);
        finished.ended(lh_core::authority::Failure {
            run,
            recorded: false,
            done: None,
            outcome: None,
            error: None,
            diagnostic: None,
        });
        let shown = finished.state.state();
        assert!(
            !shown.turn.busy
                && finished.state.activity.is_none()
                && finished.state.since.is_none()
                && !finished.state.following
        );
    }

    #[test]
    fn an_offline_view_names_auto_sleeps_until_woken_and_recovers_once() {
        let (_tmp, config, sessions) = setup("http://127.0.0.1:1", json!({}));
        let cfg = Config::load(&config, None).unwrap();
        let clock = Clock::test(None);
        let mut ui = Ui::new(cfg, &config, &sessions, clock.clone()).unwrap();
        ui.cfg.auto = true;
        let (meta, _) = ui.meta();
        assert_eq!(
            (meta.head.as_str(), meta.auto),
            ("fixture high", true),
            "auto is a token of its own"
        );
        // A quiet view sleeps until something wakes it.
        assert_eq!(
            ui.sleep(),
            None,
            "nothing due: only a key or a change wakes it"
        );
        ui.state.since = Some(clock.moment());
        clock.advance(Duration::from_millis(30));
        let spin = lh_front::state::SPIN - Duration::from_millis(30);
        assert_eq!(
            ui.sleep(),
            Some(spin),
            "a turn's time wakes it at the spinner's next step"
        );
        ui.state.since = None;
        ui.state.following = true;
        assert_eq!(ui.sleep(), Some(FOLLOW));
        ui.state.following = false;
        ui.detached = Some((0, Clock::default().now() + RETRY));
        assert!(ui.sleep().is_some_and(|wait| wait <= RETRY));
        ui.detached = None;
        // A lost ack and a new generation apply nothing again, and the
        // typing a returned prompt would conflict with survives.
        ui.path = sessions.join("one");
        ui.state.prompt.set("draft remains".into());
        ui.state.prompt.cursor = 3;
        let receipt = json!({"input": 1, "client": "0123456789abcdef", "id": 1});
        let back = json!({"receipt": receipt, "text": "identical recovered words", "fenced": true,
            "sequence": 17});
        let mut back: lh_core::authority::Returned = serde_json::from_value(back).unwrap();
        assert_eq!(ui.recover(std::slice::from_ref(&back)).unwrap(), Some(17));
        let rows = ui.state.core.body.len();
        back.sequence = 23;
        assert_eq!(ui.recover(std::slice::from_ref(&back)).unwrap(), Some(23));
        assert_eq!(
            ui.state.core.body.len(),
            rows,
            "lost ack retries only the ack"
        );
        assert_eq!(ui.applied_recovery.len(), 1);
        (back.receipt.input, back.receipt.id) = (2, 2);
        ui.recover(&[back]).unwrap();
        assert_eq!(
            ui.applied_recovery.len(),
            2,
            "equal texts are distinct receipts"
        );
        let prompt = &ui.state.prompt;
        assert_eq!((&*prompt.text, prompt.cursor), ("draft remains", 3));
    }

    #[test]
    fn settings_change_in_place_and_a_new_session_records_them_at_its_first_turn() {
        let peer = Peer::start(vec![calls("pwd"), text("a"), text("b"), text("c")]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        // Refused changes change nothing, and say why.
        let before = ui.settings();
        let refused = ["/name .hidden", "/effort max", "/cd sub"];
        let errors = ["InvalidName", "InvalidEffort", "UnknownCommand"];
        for (line, error) in refused.into_iter().zip(errors) {
            let shown = ui.enter(line);
            assert!(shown.ends_with(error), "{line}: {shown}");
        }
        assert_eq!(ui.settings(), before);
        // Before the first turn they wait, unwritten.
        assert_eq!(ui.enter("/name parser"), "name parser");
        assert_eq!(ui.enter("/name .hidden"), "InvalidName");
        assert_eq!(ui.state.meta.name.as_deref(), Some("parser"));
        // The banner names the shell the profile's command printed.
        let cwd = std::env::current_dir().unwrap();
        let words = ["env", "-C", cwd.to_str().unwrap(), "bash", "-c"].map(String::from);
        let shell = Argv::try_from(words.to_vec()).unwrap();
        assert_eq!(ui.state.meta.shell, shell.line());
        // `/shell` alone puts it in the prompt, one word per line, to change
        // and send; a program not named plainly is refused.
        ui.enter("/shell");
        assert_eq!(ui.state.prompt.text, format!("/shell\n{}", shell.text()));
        ui.state.prompt.set(String::new());
        assert_eq!(ui.enter("/shell ./sh"), "InvalidArgv");
        assert!(!ui.path.exists());
        ui.enter("run it");
        let path = ui.path.clone();
        let start = log(&path);
        assert!(start[0]["created_ms"].as_u64().unwrap() > 0);
        assert_eq!(start[0]["shell"], json!(words));
        // The frame follows the header: what every request carries.
        let frame = ["type", "model", "effort"].map(|key| start[1][key].clone());
        assert_eq!(frame, ["frame", "fixture", "high"]);
        let expected = json!({"type":"settings","name":"parser","profile":"fixture","effort":null,
            "shell":null});
        assert_eq!(settings(&path), expected);
        // Effort: listed, changed in place with what it costs the cache, and
        // back to the provider's own; each change records a frame.
        let listed = ["    default", "    low", "› * high", "3/3"];
        assert_eq!(ui.list("/effort"), listed);
        let low = "effort low; may re-read ~1000 tokens";
        assert_eq!(ui.enter("/effort low"), low);
        assert_eq!(ui.state.meta.head, "fixture low");
        assert_eq!(settings(&path)["effort"], "low");
        ui.enter("two");
        ui.enter("/effort default");
        ui.enter("three");
        assert_eq!(ui.enter("/name"), "name cleared");
        assert_eq!(settings(&path)["name"], Value::Null);
        assert_eq!(count(&sessions), 1);
        assert_eq!(of(&path, "frame", "effort"), ["high", "low", "default"]);
        let requests = peer.finish();
        let efforts = each(&requests, "/reasoning_effort");
        assert_eq!(
            efforts,
            [json!("high"), json!("high"), json!("low"), Value::Null]
        );
        for body in sent(&requests) {
            // The name is a label: it is not sent.
            assert!(!body.to_string().contains("parser"), "{body}");
        }
    }

    #[test]
    fn a_hidden_profile_is_not_listed_and_works_by_name() {
        let (_tmp, config, sessions) = setup("http://127.0.0.1:9", json!({}));
        set(&config, "other.hidden", json!(true));
        let mut ui = Ui::test(&config, &sessions, None, None);
        // Before the first turn a switch keeps or re-reads nothing.
        let listed = ["    far      far", "› * fixture  fixture", "2/2"];
        assert_eq!(ui.list("/profile"), listed);
        assert!(ui.enter("/profile other").starts_with("profile other"));
        assert_eq!(ui.cfg.name, "other");
        // The current one is listed even while hidden.
        let (far, fixture) = ("    far      far", "    fixture  fixture");
        let listed = [far, fixture, "› * other    other", "3/3"];
        assert_eq!(ui.list("/profile"), listed);
    }

    #[test]
    fn effort_is_checked_against_the_wire_that_sends_it() {
        let peer = Peer::start(vec![response(&lh_testkit::anthropic(None))]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        claude(&config, &peer.url);
        let mut a = Ui::test(&config, &sessions, None, None);
        let switched = a.enter("/profile claude");
        assert_eq!(switched, "profile claude", "free before a turn");
        a.enter("one");
        let path = a.path.clone();
        // The config now runs chat, which takes `none`; the session still
        // sends to Claude, which does not.
        edit(&config, |file| file["default"] = json!("other"));
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        // The wire the session sends with is in its frame, and the reader
        // applies it on a poll: what `/effort` answers is checked after that.
        b.read_to_end();
        let before = b.settings();
        // The status line is the newest thing said, and the authority's
        // warnings replace it: the answer is read where the key gives it.
        b.key("/effort none");
        assert_eq!(b.state.message, "InvalidEffort");
        assert_eq!(b.settings(), before);
        assert!(b.enter("/effort high").contains("effort high"));
        assert_eq!(frame(&path)["effort"], "high");
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn a_switch_to_another_wire_continues_the_session_and_views_follow() {
        let delta = json!({"content":"one","reasoning":"secret thought","reasoning_details":
            [{"type":"reasoning.text","text":"secret thought","signature":"sig"}]});
        let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"stop"}]});
        let usage = json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100}});
        let thought = response(&(events(&[choice, usage]) + "data: [DONE]\n\n"));
        let answer = response(&lh_testkit::anthropic(None));
        let peer = Peer::start(vec![thought, answer.clone(), answer]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        claude(&config, &peer.url);
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        b.shown();
        // Claude takes reasoning only with its own seal: the chat one is left out.
        let note = "changes endpoint, wire, model, effort, max_tokens, cache_ttl; \
                    re-reads ~1000 tokens; leaves out reasoning from 1 reply";
        let claude = format!("    claude   claude · {note}");
        assert_eq!(a.list("/profile")[0], claude);
        assert_eq!(a.state.question(), None);
        let switched = a.confirmed("/profile claude");
        assert_eq!(switched, format!("profile claude; {note}"));
        a.enter("two");
        // Another view follows the switch, and sends where it went.
        assert!(b.follow());
        assert_eq!(b.cfg.name, "claude");
        b.enter("three");
        assert_eq!((a.path == path, count(&sessions)), (true, 1));
        let frame = ["endpoint", "wire", "model"].map(|key| frame(&path)[key].clone());
        let url = format!("{}/claude", peer.url);
        assert_eq!(frame, [url.as_str(), "anthropic_messages", "claude"]);
        let requests = peer.finish();
        assert!(requests[0].head.starts_with("POST /model "));
        for (request, sent) in requests[1..].iter().zip(sent(&requests[1..])) {
            let head = &request.head;
            assert!(head.starts_with("POST /claude "), "{head}");
            assert_eq!(sent["max_tokens"], 64);
            assert_eq!(sent["messages"][1]["content"][0]["text"], "one");
            let sent = sent.to_string();
            assert!(
                !(sent.contains("secret thought") || sent.contains("sig\"")),
                "{sent}"
            );
        }
    }

    #[test]
    fn copying_a_fence_joins_source_pieces_but_keeps_hard_and_blank_lines() {
        use lh_front::line::{Part, Style};
        let row = |n, kind, style, text: &str| Row::new(n, kind, Line::raw(style, text.into()));
        let open = RowKind::FenceOpen { lang: 3..5 };
        let mut body = vec![
            row(1, open, Style::Secondary, "```sh"),
            row(2, RowKind::FenceBody, Style::Plain, "printf e"),
            row(3, RowKind::FenceBody, Style::Plain, "\u{301}"),
            Row::new(4, RowKind::FenceBody, Line(Vec::new())),
            row(5, RowKind::FenceBody, Style::Plain, "next"),
            row(6, RowKind::FenceClose, Style::Secondary, "```"),
        ];
        let total = 10;
        let part = |start, end| Part { start, end, total };
        (body[1].part, body[2].part) = (part(0, 8), part(8, 10));
        for clicked in 0..body.len() {
            let copied = fence_text(&body, clicked);
            assert_eq!(copied.as_deref(), Some("printf e\u{301}\n\nnext"));
        }
        body[2].part.end = 9;
        assert_eq!(
            fence_text(&body, 2),
            None,
            "a clipped suffix is never copied as complete"
        );
        body[2].part.end = 10;
        assert_eq!(
            fence_text(&body[2..], 0),
            None,
            "a clipped prefix needs its owner source"
        );
    }

    #[test]
    fn profiles_new_and_resume_choose_the_session_and_its_settings() {
        let cost = json!({"prompt_tokens":1000,"completion_tokens":100,"cost":0.0042});
        let replies = [text("two"), text("three"), text("four")];
        let peer = Peer::start([vec![reply("one", None, cost)], replies.to_vec()].concat());
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        // The fixture profile gives no rates, so the line shows no price,
        // even for a cost the provider itself reported.
        assert!(!priced(&ui));
        let first = ui.path.clone();
        // Each profile says what switching does to the provider's cache.
        let costs = "changes model, effort; re-reads ~1000 tokens, $0.002";
        let far = "    far      far · changes endpoint, model, effort; re-reads ~1000 tokens";
        let other = format!("    other    other · {costs}");
        let listed = [far, "› * fixture  fixture · keeps cache", &other, "3/3"];
        assert_eq!(ui.list("/profile"), listed);
        // A switch that costs asks first, with the cost; no keeps everything.
        assert_eq!(ui.enter("/profile oth"), "", "a unique match is enough");
        let question = format!("profile other: {costs}");
        assert_eq!(ui.state.question(), Some(question.as_str()));
        ui.press(Code::Char('n'));
        let kept = (ui.state.question(), ui.cfg.name.as_str());
        assert_eq!(kept, (None, "fixture"));
        // Another model at the same endpoint continues the session.
        let shown = ui.confirmed("/profile other");
        assert_eq!(shown, format!("profile other; {costs}"));
        assert_eq!(ui.path, first);
        ui.enter("two");
        // Each attempt is priced at the rates of the profile that made it.
        let estimates = of(&first, "attempt", "cost_usd_estimate");
        assert_eq!(estimates, [Value::Null, json!(0.003)]);
        // Another endpoint continues the session too.
        let note = "profile far; changes endpoint, model; re-reads ~1000 tokens";
        assert_eq!(ui.confirmed("/profile far"), note);
        ui.enter("three");
        assert_eq!(ui.path, first);
        let (near, far) = (format!("{}/model", peer.url), format!("{}/far", peer.url));
        let endpoints = [near.as_str(), &near, &far];
        assert_eq!(of(&first, "frame", "endpoint"), endpoints);
        assert_eq!(of(&first, "frame", "model"), ["fixture", "other", "far"]);
        // `/new` is named once its first turn creates it.
        assert!(ui.enter("/new planning").starts_with("new session"));
        assert!(!ui.path.exists());
        ui.enter("four");
        let third = ui.path.clone();
        assert_eq!(settings(&third)["name"], "planning");
        // An unnamed session displays its first prompt, not its raw id.
        let [(old, old_bytes), (new, new_bytes)] = dated([&first, &third]);
        let id = |path| session::id::id(&sessions, path);
        let (a, c) = (id(&third), id(&first));
        let listed = [
            format!("› * planning  {a} · {new} · far · {new_bytes} bytes"),
            format!("    one       {old} · far · {old_bytes} bytes"),
            "2/2".to_owned(),
        ];
        assert_eq!(ui.list("/session"), listed);
        // Several matches open the list, filtered.
        ui.key("/session far");
        assert_eq!(ui.state.prompt.text, "/session far");
        assert_eq!(ui.state.listed().unwrap().last().unwrap(), "2/2");
        ui.press(Code::Esc);
        // A name given to an unsaved session stays with it.
        ui.enter("/new");
        ui.enter("/name stray");
        // Resuming brings back the recorded profile and name.
        ui.enter("/profile other");
        let opened = format!("session {c}");
        assert!(ui.enter(&format!("/session {c}")).ends_with(&opened));
        assert_eq!((ui.name.as_deref(), ui.cfg.name.as_str()), (None, "far"));
        // A unique match opens, and an id as typed in any case.
        ui.enter("/session plan");
        assert_eq!(ui.path, third);
        let upper = format!("/session {}", c.to_uppercase());
        assert!(ui.enter(&upper).ends_with(&opened));
        assert_eq!(ui.path, first);
        let unknown = ui.enter("/session zzzzzzzz");
        assert!(
            unknown.starts_with("UnknownSession") && unknown.contains("zzzzzzzz"),
            "{unknown}"
        );
        // Enter on the list opens the choice.
        ui.key("/session");
        ui.press(Code::Up);
        ui.press(Code::Enter);
        assert!(ui.shown().contains("four"));
        assert_eq!(ui.name.as_deref(), Some("planning"));
        // Applying the same profile preserves selection: MCP lifetime belongs to
        // the shared authority, not to an otherwise unused UI Arc.
        let selected = ui.path.clone();
        assert_eq!(ui.enter("/profile far"), "profile far");
        assert_eq!(ui.path, selected);
        let back = format!("/session {c}");
        for (command, says) in [("/new", "new session"), (back.as_str(), "session")] {
            assert!(ui.enter(command).contains(says));
            if command == "/new" {
                assert!(ui.state.take().is_empty(), "a new session adds no turn");
            }
        }
        ui.enter("/session planning");
        assert_eq!((&ui.path, count(&sessions)), (&third, 2));
        assert_eq!(settings(&first)["name"], Value::Null);
        // A name given as a session opens renames it, and the cost reads back.
        drop(ui);
        let reopened = Ui::test(&config, &sessions, Some(&first), Some("titled"));
        assert_eq!(settings(&first)["name"], "titled");
        // Both attempts were priced, and the log keeps their sum; the
        // profiles the session ran with give no rates, so no line shows it.
        assert_eq!(reopened.state.usage.cost_usd, 0.0072);
        assert!(!priced(&reopened));
        assert_eq!(count(&sessions), 2);
        let requests = peer.finish();
        let paths: Vec<_> = (requests.iter())
            .map(|r| r.head.split(' ').nth(1).unwrap())
            .collect();
        assert_eq!(paths, ["/model", "/model", "/far", "/far"]);
        let models = ["fixture", "other", "far", "far"];
        assert_eq!(each(&requests, "/model"), models);
    }

    #[test]
    fn session_takes_an_id_whatever_it_looks_like() {
        let peer = Peer::start(vec![text("one"), text("two")]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        // A session note names no directory, since no OS gives one.
        lh_host::file::create_dir(&sessions).unwrap();
        let (padded, three) = (sessions.join("01"), sessions.join("3"));
        Ui::test(&config, &sessions, Some(&padded), None).enter("one");
        let mut ui = Ui::test(&config, &sessions, Some(&three), None);
        ui.enter("two");
        // Newest first by explicit filesystem mtime, with prompt labels.
        let [(old, old_bytes), (new, new_bytes)] = dated([&padded, &three]);
        let listed = [
            format!("› * two  {new} · fixture · {new_bytes} bytes"),
            format!("    one  {old} · fixture · {old_bytes} bytes"),
            "2/2".to_owned(),
        ];
        assert_eq!(ui.list("/session"), listed);
        // Labels never replace the exact ids used to select a session.
        let choices = ui.choices("session").unwrap();
        let ids: Vec<_> = (choices.iter())
            .map(|c| (c.value.as_str(), c.label.as_str()))
            .collect();
        assert_eq!(ids, [("3", "two"), ("01", "one")]);
        // An id is the session of that name, digits or not.
        for (id, path) in [("01", &padded), ("3", &three)] {
            let shown = ui.enter(&format!("/session {id}"));
            assert!(shown.ends_with(&format!("session {id}")), "{shown}");
            assert_eq!(&ui.path, path);
        }
        // Anything that is not an id is refused as an argument.
        assert!(ui.enter("/session ..").starts_with("InvalidArgument"));
        assert_eq!(ui.path, three);
    }

    #[test]
    fn a_new_session_whose_log_appears_first_is_refused_and_unchanged() {
        let peer = Peer::start(vec![text("a")]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        lh_host::file::create_dir(&sessions).unwrap();
        let path = sessions.join("k7m2x9qd");
        let mut ui = Ui::test(&config, &sessions, Some(&path), None);
        // Another lh writes the id's log before this view's first turn.
        Ui::test(&config, &sessions, Some(&path), None).enter("other");
        let before = fs::read(path.join(session::LOG)).unwrap();
        let shown = ui.enter("mine");
        assert!(shown.contains("SessionChanged"), "{shown}");
        assert_eq!(fs::read(path.join(session::LOG)).unwrap(), before);
        assert_eq!(ui.state.prompt.text, "mine");
    }

    #[test]
    fn a_session_keeps_its_frame_until_the_config_is_applied() {
        let peer = Peer::start(vec![text("a"), text("b"), text("c"), text("d")]);
        let (tmp, config, sessions) = setup(&peer.url, json!({"rules": ["rules.md"]}));
        let rules = tmp.path().join("rules.md");
        fs::write(&rules, "original rules\n").unwrap();
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        let first = ui.path.clone();
        // A changed config changes no request, nor does a name; each turn
        // says what applying it costs.
        fs::write(&rules, "changed rules\n").unwrap();
        let warning = "config changed: `/profile fixture` applies it \
                       (changes instructions; re-reads ~1000 tokens)";
        assert!(ui.enter("two").contains(warning));
        assert_eq!(ui.enter("/name kept"), "name kept");
        assert!(ui.state.take().is_empty(), "a name is no conversation");
        // The same profile again applies it, in the same session.
        let note = "profile fixture; changes instructions; re-reads ~1000 tokens";
        assert_eq!(ui.confirmed("/profile fixture"), note);
        ui.enter("three");
        assert_eq!(ui.path, first);
        let frames = of(&first, "frame", "instructions");
        assert_eq!(frames, ["original rules\n", "changed rules\n"]);
        // A new session takes today's.
        fs::write(&rules, "newest rules\n").unwrap();
        ui.enter("/new");
        ui.enter("four");
        assert_ne!(ui.path, first);
        let requests = peer.finish();
        let system = ["original rules", "original rules", "changed rules"];
        let system = [&system[..], &["newest rules"]].concat();
        assert_eq!(each(&requests, "/messages/0/content"), system);
        // Until applied, all but the new messages is the same, byte for byte.
        let mut bodies = sent(&requests);
        let (old, new) = (bodies[0]["messages"].take(), bodies[1]["messages"].take());
        assert_eq!(bodies[0].to_string(), bodies[1].to_string());
        assert_eq!(old.as_array().unwrap()[..], new.as_array().unwrap()[..2]);
    }

    #[test]
    fn a_change_here_records_only_its_own_field_over_the_newest_frame() {
        let peer = Peer::start(vec![text("a"), text("b"), text("c")]);
        let (tmp, config, sessions) = setup(&peer.url, json!({"rules": ["rules.md"]}));
        let rules = tmp.path().join("rules.md");
        fs::write(&rules, "original rules\n").unwrap();
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let newest = || ["effort", "instructions"].map(|key| frame(&path)[key].clone());
        // A config edit waits to be applied: `/effort` records the effort
        // alone, over the frame the session has.
        fs::write(&rules, "changed rules\n").unwrap();
        assert!(a.enter("two").contains("config changed"));
        let shown = a.enter("/effort low");
        assert_eq!(shown, "effort low; may re-read ~1000 tokens");
        assert_eq!(newest(), ["low", "original rules\n"]);
        // Instructions another view edited stay under a change here, made
        // before this view read them; once read, they are no config change.
        let owner = a.worker.as_ref().unwrap().owner();
        let captured = owner.facts().settled().unwrap();
        owner.edit(&captured, None, Some("mine\n".into())).unwrap();
        a.enter("/effort default");
        assert_eq!(newest(), ["default", "mine\n"]);
        // The frame another view settled is read here before the next turn.
        a.read_to_end();
        let shown = a.enter("three");
        assert!(!shown.contains("config changed"), "{shown}");
        // Applying the config says what it changes, and that the edited
        // instructions give way.
        let shown = a.confirmed("/profile fixture");
        assert!(shown.contains("changes instructions;"), "{shown}");
        assert!(shown.contains("edited with ctrl-g give way"), "{shown}");
        assert_eq!(newest(), ["default", "changed rules\n"]);
        let system = each(&peer.finish(), "/messages/0/content");
        assert_eq!(system, ["original rules", "original rules", "mine"]);
    }

    #[test]
    fn a_failed_reload_keeps_the_last_validated_config_and_resolved_prompts_in_the_runtime() {
        let peer = Peer::start(vec![text("answer"), text("summary")]);
        let tmp = tempdir();
        let prompt = tmp.path().join("custom.txt");
        fs::write(&prompt, "custom prompt retained exactly\n").unwrap();
        let tools = json!({"shell": prompt, "mcp": prompt, "agent": prompt});
        let extra = json!({"rules": [prompt], "compact": [prompt], "resume": [prompt],
            "tool_descriptions": tools});
        let (config, sessions) = config_in(tmp.path(), &peer.url, extra);
        let mut ui = Ui::test(&config, &sessions, None, None);
        let tools = lh_config::settings::frame(&ui.cfg, &[]).tools;
        let tools = lh_core::conversation::placed(&tools, ui.cfg.shell.as_ref().unwrap());
        let shell = tools[0]["description"].clone();
        fs::remove_file(&config).unwrap();
        fs::remove_file(&prompt).unwrap();
        let shown = ui.enter("one");
        assert!(
            shown.contains("config not read, the last stays") && shown.contains("answer"),
            "{shown}"
        );
        let shown = ui.enter("/compact");
        assert!(
            shown.contains("summary") && !shown.contains("RemoteTurnFailed"),
            "{shown}"
        );
        let requests = peer.finish();
        let custom = "custom prompt retained exactly";
        assert_eq!(each(&requests, "/messages/0/content"), [custom; 2]);
        let described = each(&requests, "/tools/0/function/description");
        assert_eq!(described, [shell.clone(), shell]);
        let compaction = &sent(&requests)[1]["messages"];
        let last = compaction.as_array().unwrap().last().unwrap();
        assert_eq!(last["content"], format!("{custom}\n"));
    }

    #[test]
    fn a_session_whose_profile_is_hidden_or_gone_opens_unchanged() {
        let peer = Peer::start(vec![text("a")]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("/profile other");
        a.enter("one");
        let path = a.path.clone();
        drop(a);
        let before = fs::read(path.join(session::LOG)).unwrap();
        // The session's last profile is hidden: it still continues there.
        set(&config, "other.hidden", json!(true));
        assert_eq!(resume(&config, &path, &sessions).0.name, "other");
        // Gone, with no default: the own pick is the first by name not hidden.
        edit(&config, |file| {
            file["profiles"].as_object_mut().unwrap().remove("other");
            file.as_object_mut().unwrap().remove("default");
            file["profiles"]["far"]["hidden"] = json!(true);
        });
        let (cfg, _inspection) = resume(&config, &path, &sessions);
        assert_eq!(cfg.name, "fixture");
        let mut b = Ui::new(cfg.clone(), &config, &sessions, Clock::test(None)).unwrap();
        b.open(cfg, path.clone(), None).unwrap();
        // Nothing is written, and the note says how to go on.
        assert_eq!(fs::read(path.join(session::LOG)).unwrap(), before);
        let shown = b.shown();
        let note = "profile other is not in the config";
        assert!(shown.contains(note), "{shown}");
        // A change here records only itself.
        b.enter("/name kept");
        let logged = settings(&path);
        assert_eq!([&logged["profile"], &logged["name"]], ["other", "kept"]);
        assert_eq!(of(&path, "frame", "model"), ["other"]);
        peer.finish();
    }

    #[test]
    fn a_prompt_past_the_tier_is_priced_at_its_rates() {
        let peer = Peer::start(vec![text("one"), text("two")]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let above =
            json!({"tokens": 999, "input_usd_per_million": 4.0, "output_usd_per_million": 20.0});
        set(&config, "other.cost.above", above);
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        // The last prompt, 1000 tokens, is past the tier: both the re-read
        // and the next attempt use its rates.
        let note = "profile other; changes model, effort; re-reads ~1000 tokens, $0.004";
        assert_eq!(ui.confirmed("/profile other"), note);
        ui.enter("two");
        let estimates = of(&ui.path, "attempt", "cost_usd_estimate");
        assert_eq!(estimates, [Value::Null, json!(0.006)]);
        peer.finish();
    }

    #[test]
    fn an_attempt_is_priced_only_at_rates_for_its_model() {
        let usage = json!({"prompt_tokens":1000,"completion_tokens":100});
        let replies = ["a", "b", "c"].map(|r| reply(r, None, usage.clone()));
        let peer = Peer::start(replies.to_vec());
        let (_tmp, config, sessions) = setup(&peer.url, json!({"default": "other"}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        // The config names another model, not yet applied: its rates are not
        // the price of the model the request goes to.
        set(&config, "other.model", json!("renamed"));
        ui.enter("two");
        ui.confirmed("/profile other");
        ui.enter("three");
        let estimates = of(&ui.path, "attempt", "cost_usd_estimate");
        assert_eq!(estimates, [json!(0.003), Value::Null, json!(0.003)]);
        let models = ["other", "other", "renamed"];
        assert_eq!(each(&peer.finish(), "/model"), models);
    }

    #[test]
    fn prompts_sent_during_a_turn_join_it_and_a_cancel_returns_the_rest() {
        let replies = [calls("true"), text("a"), text("b")];
        // Each reply waits for a go, so prompts come while it is pending.
        let ((arrived, arrivals), (go, gate)) = (mpsc::channel(), mpsc::channel());
        let peer = Peer::serve(3, move |n, stream| {
            let _ = arrived.send(n);
            if gate.recv_timeout(HANG).is_ok() {
                let _ = stream.write_all(&replies[n]);
            }
        });
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        let at = |ui: &mut Ui<'_>, n: usize| assert_eq!(ui.pump(|_| arrivals.try_recv().ok()), n);
        ui.key("first");
        at(&mut ui, 0);
        // Sent before a call: it goes in after the call, at the next request.
        ui.key("second");
        ui.key("/name during");
        assert!(ui.shown().ends_with("name during"));
        go.send(()).unwrap();
        at(&mut ui, 1);
        // Sent before the reply that would end the turn: the turn goes on.
        ui.key("third");
        go.send(()).unwrap();
        at(&mut ui, 2);
        ui.key("fourth");
        let owner = ui.worker.as_ref().unwrap().owner();
        let queued = owner.status(false).unwrap().queued;
        assert_eq!(queued.len(), 1, "only the fourth prompt remains queued");
        assert!(!(ui.act(Action::Cancel, &mut terminal::tests::undrawn())).unwrap());
        ui.idle();
        // Idle alone does not prove the returned receipt reached this view.
        ui.pump(|ui| {
            ui.follow();
            let mut applied = ui.applied_recovery.iter();
            let back = applied.any(|(path, receipt)| path == &ui.path && receipt == &queued[0]);
            (ui.state.prompt.text == "fourth" && back).then_some(())
        });
        let shown = ui.shown();
        let disposition = "not processed; recovered prompt is in Up history";
        let said = shown.lines().filter(|row| *row == disposition).count();
        assert_eq!(said, 1, "{shown}");
        assert_eq!(ui.state.prompt.text, "fourth");
        drop(go);
        let requests: Vec<_> = peer.finish().iter().map(body).collect();
        assert!(requests[1].contains("second") && !requests[1].contains("third"));
        assert!(requests[2].contains("third"));
        assert_eq!(logged(&ui.path), ["first", "second", "third"]);
        // The name given during the turn went in as it ended.
        assert_eq!(settings(&ui.path)["name"], "during");
    }

    #[test]
    fn empty_enter_interrupts_a_response_and_sends_every_queued_prompt_once() {
        // No reply or timer releases the first request: only cancellation.
        let (peer, arrived, _go) = held(vec![Vec::new(), text("done")], 0);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.key("first");
        ui.pump(|_| arrived.try_recv().ok());
        ui.pump(|ui| ui.rule().contains("requested").then_some(()));
        assert!(!ui.state.rule().contains("generating"));
        ui.key("second\nwhole message");
        ui.key("third");
        ui.press(Code::Enter);
        assert_eq!(ui.state.activity, Some("interrupting"));
        assert!(
            ui.worker.as_ref().unwrap().stopped(),
            "ignore buffered old approvals until the successor is observed"
        );
        // The queued prompts go as the turn ends; this view learns the successor runs from its next
        // poll, which is what clears the interrupted run's cancellation.
        ui.pump(|ui| {
            let idle = !ui.working() && ui.state.activity.is_none();
            (idle && !ui.worker.as_ref().is_some_and(Worker::stopped)).then_some(())
        });
        assert!(!ui.pinned() && !ui.shown().contains("returned"));
        let worker = ui.worker.as_ref().unwrap();
        let (live, run, activity) = (worker.live(), worker.run(), ui.state.activity);
        assert!(
            !worker.stopped(),
            "live {live:?} target {run:?} activity {activity:?}"
        );
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        let users = ["first", "second\nwhole message", "third"];
        assert_eq!(asked(&requests, 1), users);
        assert_eq!(logged(&ui.path), users);
        assert_eq!(of(&ui.path, "started", "type").len(), 2);
    }

    #[test]
    fn empty_enter_cancels_a_running_command_before_sending_the_queue() {
        let Some(shell) = lh_testkit::bash() else {
            eprintln!("skip: bash is unavailable for the command-cancellation fixture");
            return;
        };
        let tmp = tempdir();
        let wait = tmp.path().join("wait");
        let fifo = std::ffi::CString::new(wait.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: fifo is a NUL-terminated path in this test's private directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // A command has no directory of its own: it writes where lh runs.
        let at = tmp.path().display();
        let command = format!(
            "printf ready > {at}/started; read value < {at}/wait; printf wrong > {at}/completed"
        );
        let peer = Peer::start(vec![calls(&command), text("done")]);
        let shell = format!(
            "printf '%s\\n' {} -c",
            lh_core::text::shell_word(shell.to_str().unwrap())
        );
        let extra = json!({"shell": shell, "policy": {"shell": "allow"}});
        let (config, sessions) = config_in(tmp.path(), &peer.url, extra);
        let mut ui = Ui::test(&config, &sessions, None, None);
        let home = |name: &str, dir: &str| (name.into(), tmp.path().join(dir).into());
        let homes = "HOME=|XDG_CONFIG_HOME=config|XDG_STATE_HOME=state|XDG_CACHE_HOME=cache";
        let homes = homes.split('|').map(|it| it.split_once('=').unwrap());
        let variables = lh_host::executor::Variables::new(homes.map(|(n, d)| home(n, d)).collect());
        ui.cfg.variables = std::sync::Arc::new(variables);
        let seen = ui.worker.as_ref().map(Worker::seen);
        let worker = ui.worker.as_mut().unwrap();
        let first = Task::Prompt("first".into());
        worker.admit(&ui.cfg, first, seen, true).unwrap();
        ui.state.activity = Some("working");
        ui.state.since = Some(ui.clock.moment_at(worker.started));
        ui.pump(|_| tmp.path().join("started").is_file().then_some(()));
        ui.key("second");
        ui.key("third");
        ui.press(Code::Enter);
        ui.idle();
        assert!(!tmp.path().join("completed").exists() && !ui.pinned());
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(asked(&requests, 1), ["first", "second", "third"]);
        let cancelled = |r: &Value| r["message"]["result"]["status"] == "cancelled";
        assert!(log(&ui.path).iter().any(cancelled));
    }

    #[test]
    fn rewind_and_compact_edit_the_conversation() {
        let replies = "alpha|beta|gamma|first summary|delta|second summary|e".split('|');
        let peer = Peer::start(replies.map(|r| text(&format!("{r} reply"))).collect());
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        assert_eq!(ui.enter("/rewind"), "NothingToRewind");
        assert!(ui.enter("/compact").contains("NothingToCompact"));
        ui.enter("alpha 3");
        ui.enter("beta");
        // The last prompt and what followed go; the prompt holds it again.
        let listed = "›   beta     drops 1 prompt|    alpha 3  drops 2 prompts|2/2";
        assert_eq!(
            ui.list("/rewind").join("|"),
            listed,
            "newest first, each with what it drops"
        );
        // A count is never matched against the prompts' text.
        assert_eq!(ui.enter("/rewind 3"), "NothingToRewind");
        ui.key("/rewind");
        ui.press(Code::Enter);
        let shown = ui.shown();
        assert!(
            shown.ends_with("rewound 1 prompt; the model no longer sees them")
                && !shown.contains("beta reply"),
            "{shown}"
        );
        assert_eq!(ui.state.prompt.text, "beta");
        assert!(log(&ui.path).contains(&json!({"type":"edit","messages":[0,1,2]})));
        ui.enter("gamma");
        // Without text, `/compact` sends the built-in compaction prompt.
        let shown = ui.enter("/compact");
        assert!(shown.contains("compacted: 4 messages removed"), "{shown:?}");
        ui.enter("delta");
        assert!(ui.enter("/compact keep names").contains("compacted: "));
        ui.enter("epsilon");
        let requests: Vec<_> = peer.finish().iter().map(body).collect();
        assert!(requests[2].contains("alpha reply") && !requests[2].contains("beta"));
        assert!(requests[3].contains("Replace the conversation above"));
        assert!(requests[4].contains("first summary") && !requests[4].contains("alpha"));
        // A compaction keeps only its prompt and the summary.
        let last = &requests[6];
        assert!(
            last.contains("keep names") && last.contains("second summary"),
            "{last}"
        );
        assert!(
            !last.contains("delta") && !last.contains("Summarize"),
            "{last}"
        );
    }

    #[test]
    fn archive_hides_the_session_and_starts_a_new_one_but_leaves_what_it_cannot_remove() {
        let peer = Peer::start(vec![text("one"), text("two")]);
        let (tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        // Nothing was written, so there is nothing to archive.
        let nothing = "nothing to archive: this session has no log";
        assert_eq!(ui.enter("/archive"), nothing);
        assert!(!ui.path.exists());
        ui.enter("one");
        ui.enter("/name plan");
        let old = ui.path.clone();
        let id = session::id::id(&sessions, &old);
        assert!(old.join(session::LOG).is_file());
        // A child session goes with it, and archiving asks nothing.
        let child = old.join("agents").join("review");
        lh_host::file::create_dir(&child).unwrap();
        let shown = ui.enter("/archive");
        let new = ui.path.clone();
        let new_id = session::id::id(&sessions, &new);
        assert_ne!(new, old);
        // Marked, never deleted: the session, its log and its child stay.
        assert!(old.join(session::LOG).is_file());
        assert!(old.join(session::REMOVED).is_file() && child.join(session::REMOVED).is_file());
        assert!(!new.exists(), "a new session is written by its first turn");
        assert_eq!(ui.name, None, "the name went with the session");
        assert_eq!(ui.state.meta.id, new_id);
        assert!(shown.contains(&format!("new session {new_id}")), "{shown}");
        let archived = format!("archived session {id}: its files stay");
        assert!(shown.ends_with(&archived), "{shown}");
        // The next turn writes the new session, and the old one stays listed nowhere while its
        // files stay readable.
        let shown = ui.enter("two");
        assert!(shown.lines().any(|row| row == "two"), "{shown}");
        assert!(new.join(session::LOG).is_file());
        let records = log(&new);
        let message =
            |r: &Value| r["message"]["role"] == "assistant" && r["message"]["content"] == "two";
        assert!(records.iter().any(message));
        assert!(of(&new, "done", "outcome").contains(&json!("completed")));
        assert!(!ui.list("/session").iter().any(|row| row.contains(&id)));
        // A session opened by its own path is not under the sessions root.
        drop(ui);
        let outside = tmp.path().join("mine");
        fs::rename(&new, &outside).unwrap();
        let mut ui = Ui::test(&config, &sessions, Some(&outside), None);
        ui.shown();
        let kept = "not archived: this session is outside the sessions root";
        assert_eq!(ui.enter("/archive"), kept);
        assert!(outside.join(session::LOG).is_file());
        assert_eq!((ui.path, peer.finish().len()), (outside, 2));
    }

    #[test]
    fn delete_removes_the_session_and_its_children_and_starts_a_new_one() {
        let peer = Peer::start(vec![text("one")]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        // Nothing was written, so there is nothing to delete.
        let nothing = "nothing to delete: this session has no log";
        assert_eq!(ui.enter("/delete"), nothing);
        assert!(!ui.path.exists());
        ui.enter("one");
        let old = ui.path.clone();
        let id = session::id::id(&sessions, &old);
        // A child session goes with it, and the question counts them.
        let child = old.join("agents").join("review");
        lh_host::file::create_dir(&child).unwrap();
        lh_host::file::create_file(&child.join(session::LOG), b"").unwrap();
        // Nothing goes until the question is answered, and no keeps it.
        let question = format!("delete session {id} and 1 child session: their files are gone");
        assert_eq!(ui.enter("/delete"), "");
        assert_eq!(ui.state.question(), Some(question.as_str()));
        ui.press(Code::Char('n'));
        assert!(old.join(session::LOG).is_file() && child.join(session::LOG).is_file());
        let shown = ui.confirmed("/delete");
        let new = ui.path.clone();
        let new_id = session::id::id(&sessions, &new);
        assert_ne!(new, old);
        // Gone: the session, its log and its child name nothing.
        assert!(!old.exists() && !child.exists());
        assert!(!new.exists(), "a new session is written by its first turn");
        assert_eq!(ui.state.meta.id, new_id);
        assert!(shown.contains(&format!("new session {new_id}")), "{shown}");
        let deleted = format!("deleted session {id}: its files are gone");
        assert!(shown.ends_with(&deleted), "{shown}");
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn archive_requires_idle_work_not_a_free_lifetime_lock() {
        let (peer, arrived, go) = held(vec![text("one"), text("one")], 1);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        let path = ui.path.clone();
        // An idle owner's lock refuses an external writer, but not a prompt.
        assert!(busy(&path));
        let log = fs::File::open(path.join(session::LOG)).unwrap();
        assert!(
            !file::lock(&log).unwrap(),
            "the idle owner still owns its journal"
        );
        ui.key("two");
        arrived.recv_timeout(HANG).unwrap();
        assert_eq!(ui.retire(false, false).unwrap_err().name(), "Busy");
        assert!(path.exists());
        go.send(()).unwrap();
        ui.idle();
        ui.settled();
        // Settling folds the completed turn but does not consume its rows.
        let shown = ui.shown();
        assert!(shown.starts_with("\ntwo\n\none\n"), "{shown}");
        assert_eq!(
            shown.lines().filter(|row| *row == "two").count(),
            1,
            "{shown}"
        );
        let id = session::id::id(&sessions, &path);
        let before = fs::read(path.join(session::LOG)).unwrap();
        let shown = ui.enter("/archive");
        let archived = format!("archived session {id}: its files stay");
        assert!(shown.ends_with(&archived), "{shown}");
        assert_eq!(fs::read(path.join(session::LOG)).unwrap(), before);
        assert!(path.join(session::LOG).is_file() && path.join(session::REMOVED).is_file());
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn an_explicit_compaction_rejects_tools_and_returns_to_idle() {
        let peer = Peer::start(vec![text("first"), calls("true"), text("later")]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("first");
        let shown = ui.enter("/compact");
        assert!(shown.contains("SummaryToolCall"), "{shown}");
        assert!(ui.state.activity.is_none());
        let records = log(&ui.path);
        assert!(!records.iter().any(|r| r["type"] == "policy"));
        let called = |r: &Value| r["message"]["tool_calls"][0].is_object();
        assert!(!records.iter().any(called));
        ui.enter("new work");
        let requests = peer.finish();
        assert_eq!(requests.len(), 3);
        let last = body(&requests[2]);
        assert!(last.contains("new work") && !last.contains("Replace the conversation above"));
    }

    #[test]
    fn empty_enter_interrupts_startup_compaction_and_preserves_the_initial_prompt() {
        // The startup summary never ends naturally.
        let (peer, arrived, _go) = held(vec![text("seed answer"), Vec::new(), text("done")], 1);
        let (_tmp, config, sessions) = setup(&peer.url, json!({"compact_threshold": 100}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("seed");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ui.key("initial waiting for compaction");
            ui.pump(|_| arrived.try_recv().ok());
            // Provider arrival can precede the foreground applying its event.
            ui.pump(|ui| (ui.state.activity == Some("compacting")).then_some(()));
            ui.key("queued one");
            ui.key("queued two");
            ui.press(Code::Enter);
            assert_eq!(ui.state.activity, Some("interrupting"));
            ui.idle();
        }));
        if let Err(panic) = result {
            // Only this fixture's blocked summary can hold peer teardown.
            ui.cancel();
            std::panic::resume_unwind(panic);
        }
        let requests = peer.finish();
        assert_eq!(
            requests.len(),
            3,
            "the forced restart must not request another summary"
        );
        let users = ["seed", "initial waiting for compaction", "queued one"];
        let users = [&users[..], &["queued two"]].concat();
        assert_eq!(asked(&requests, 2), users);
        assert_eq!(logged(&ui.path), users);
    }

    #[test]
    fn an_explicit_compaction_delivers_queued_work_only_after_the_summary() {
        let replies = vec![text("first"), text("summary"), text("continued")];
        let (peer, arrived, go) = held(replies, 1);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("first");
        ui.key("/compact");
        ui.pump(|_| arrived.try_recv().ok());
        ui.key("continue explicitly\nkeep the second line");
        go.send(()).unwrap();
        ui.idle();
        let requests = peer.finish();
        assert_eq!(requests.len(), 3);
        assert!(!body(&requests[1]).contains("continue explicitly"));
        let last = body(&requests[2]);
        assert!(last.contains("continue explicitly\\nkeep the second line"));
        assert!(!last.contains("\"content\":\"first\""));
        let records = log(&ui.path);
        let at = |hit: fn(&Value) -> bool| records.iter().position(hit).unwrap();
        let queued = at(|r| r["message"]["content"] == "continue explicitly\nkeep the second line");
        assert!(at(|r| r["type"] == "edit") < queued);
        assert!(!records.iter().any(|r| r["message"]["prompt"] == "resume"));
    }

    #[test]
    fn automatic_midturn_compaction_resumes_before_delivering_queued_work() {
        let replies = vec![calls("true"), text("summary"), text("continued")];
        let (peer, arrived, go) = held(replies, 1);
        let (_tmp, config, sessions) = setup(&peer.url, json!({"compact_threshold":2}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.key("first");
        ui.pump(|_| arrived.try_recv().ok());
        ui.key("queued work\nsecond line");
        go.send(()).unwrap();
        ui.idle();
        let requests = peer.finish();
        assert_eq!(requests.len(), 3);
        assert!(!body(&requests[1]).contains("queued work"));
        let sent = sent(&requests);
        let messages = sent[2]["messages"].as_array().unwrap();
        let tail: Vec<_> = (messages[2..].iter())
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        let resume = lh_host::config::RESUME;
        assert_eq!(tail, ["summary", resume, "queued work\nsecond line"]);
        let records = log(&ui.path);
        let at = |hit: fn(&Value) -> bool| records.iter().position(hit).unwrap();
        let resume = at(|r| r["message"]["prompt"] == "resume");
        let queued = at(|r| r["message"]["content"] == "queued work\nsecond line");
        assert!(at(|r| r["type"] == "edit") < resume && resume < queued);
    }

    #[test]
    fn cancelling_a_summary_restores_history_and_returns_full_queued_input() {
        let (peer, arrived, _go) = held(vec![text("answer"), Vec::new(), text("answer")], 1);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("first");
        ui.key("/compact");
        ui.pump(|_| arrived.try_recv().ok());
        ui.key("undelivered\nfull text");
        ui.act(Action::Cancel, &mut terminal::tests::undrawn())
            .unwrap();
        ui.idle();
        ui.settled();
        assert_eq!(ui.state.prompt.text, "undelivered\nfull text");
        assert!(ui.state.activity.is_none());
        assert!(log(&ui.path).contains(&json!({"type":"edit","messages":[0,1,2]})));
        ui.enter("recovered");
        let last = body(&peer.finish()[2]);
        assert!(last.contains("first") && last.contains("recovered"));
        assert!(!last.contains("undelivered") && !last.contains("Replace the conversation above"));
    }

    #[test]
    fn every_view_follows_the_log_and_a_prompt_answers_only_what_it_saw() {
        let peer = Peer::start(["first", "second", "third", "fourth"].map(text).to_vec());
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        b.shown();
        // A view's own writes neither show again nor stop its prompts.
        a.enter("/effort low");
        assert!(!a.enter("two").contains("SessionChanged"));
        a.follow();
        let own = a.shown();
        assert!(!own.contains("second"), "its own turn is shown once: {own}");
        // Another view shows them as they come, and takes the settings.
        assert!(b.follow());
        let shown = b.shown();
        assert!(shown.contains("two\n\nsecond\n"), "{shown}");
        assert_eq!(b.state.meta.head, "fixture low");
        assert!(!b.follow());
        // A prompt sent before the view read what changed answers nothing, and comes back once the
        // change is shown.
        b.enter("three");
        let shown = a.enter("four");
        assert!(shown.contains("the prompt is back") && shown.contains("SessionChanged"));
        assert_eq!(a.state.prompt.text, "four");
        // A runtime resync may already have shown the new history while reporting refusal.
        // Otherwise the ordinary tail reader supplies it.
        a.follow();
        let followed = a.shown();
        assert_eq!((shown + &followed).matches("three\n\nthird\n").count(), 1);
        assert!(a.enter("four").contains("fourth"));
        // Settings this view cannot take are noted, and its own kept.
        let mut taken = a.settings();
        (taken.name, taken.profile) = (Some("shared".into()), "gone".into());
        a.write(Record::Settings(taken));
        assert!(a.follow());
        let noted = "name shared; profile gone not followed: UnknownProfile";
        assert_eq!(a.shown(), noted);
        assert_eq!(
            (a.name.as_deref(), a.cfg.name.as_str()),
            (Some("shared"), "fixture")
        );
        // During another's turn the picker lists the session and opens it, and a prompt here is
        // refused.
        assert!(busy(&path));
        let inventory = session::list::inventory(&sessions, 8).unwrap();
        let row = inventory.entries.iter().find(|row| row.path == path);
        assert!(!row.unwrap().busy, "idle resident owner is not active work");
        assert!(a.enter("/session shared").contains("four"));
        // Another view shows that turn too, as its own reader reaches it: a read no edit below can
        // be ordered against, so wait for its rows.
        let followed = b.shown_until(|shown| shown.lines().any(|row| row == "fourth"));
        assert!(followed.lines().any(|row| row == "four"), "{followed}");
        // Both views hold the log this edit changes before it is made.
        b.read_to_end();
        a.read_to_end();
        // An edit of its own is not shown again, and another view says so,
        // showing the log again without the rows the edit turned back.
        let rewound = a.enter("/rewind 1");
        assert!(rewound.contains("rewound 1 prompt"), "{rewound}");
        a.follow();
        let own = a.shown();
        assert!(!own.contains("the log changed"), "{own}");
        let note = "the log changed; shown again";
        let shown = b.shown_until(|shown| shown.lines().any(|row| row == note));
        let row = |text: &str| shown.lines().any(|row| row == text);
        assert!(
            row("three") && row("third") && !shown.contains("fourth"),
            "{shown}"
        );
        // A log that no longer goes on from what was read is shown again.
        let log = path.join(session::LOG);
        cut(&log, fs::metadata(&log).unwrap().len() - 1);
        let shown = b.shown_until(|shown| shown.lines().any(|row| row == note));
        assert!(shown.contains(note), "{shown}");
        assert_eq!(peer.finish().len(), 4);
    }

    #[test]
    fn unfolding_a_block_reads_the_rows_after_a_settings_change_in_any_view() {
        let peer = Peer::start(vec![calls("pwd"), text("one")]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let open =
            |ui: &Ui| (ui.state.core.body.iter()).any(|row| row.text().starts_with(" ▾ 1 call"));
        // The frame this view writes itself moves no order, so the rows shown
        // still address the same records and the click reads them.
        a.enter("/effort low");
        let shown = a.click(" ▸ 1 call");
        assert!(!shown.contains("Changed"), "{shown}");
        assert!(open(&a), "the block opens: {shown}");
        // And another view's frame moves no order either.
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        b.enter("/effort high");
        assert!(a.follow());
        let shown = a.click(" ▾ 1 call");
        assert!(!shown.contains("Changed"), "{shown}");
        assert!(!open(&a), "the block folds: {shown}");
        assert_eq!(peer.finish().len(), 2, "one turn, asked once");
    }

    #[test]
    fn a_click_on_a_block_an_edit_left_behind_reads_the_log_again() {
        let replies = vec![calls("true"), text("summary"), text("continued")];
        let (peer, arrived, go) = held(replies, 1);
        let (_tmp, config, sessions) = setup(&peer.url, json!({"compact_threshold":2}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.key("first");
        ui.pump(|_| arrived.try_recv().ok());
        ui.key("queued work\nsecond line");
        go.send(()).unwrap();
        ui.idle();
        ui.settled();
        // The compaction replaced the rows the block was folded in: the block
        // is not the owner's any more, so the click reads the log again.
        let shown = ui.click(" ▸ 1 call");
        assert!(!shown.contains("Changed"), "{shown}");
        assert!(shown.contains("the log changed; shown again"), "{shown}");
        assert_eq!(peer.finish().len(), 3);
    }

    #[test]
    fn switching_to_a_running_session_keeps_its_turns_start() {
        let (peer, arrived, go) = held(vec![text("one")], 0);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.key("one");
        arrived.recv_timeout(HANG).unwrap();
        let path = a.path.clone();
        let started = last(&path, "started")["at_ms"].as_u64().unwrap();
        // This view opens the session 75 s after the turn began.
        let clock = Clock::test(None);
        clock.advance(Duration::from_secs(75));
        let cfg = Config::load(&config, None).unwrap();
        let mut b = Ui::new(cfg.clone(), &config, &sessions, clock).unwrap();
        b.state.local.width = 1000;
        b.open(cfg, path, None).unwrap();
        let expected = Duration::from_millis(lh_host::clock::TEST_START_MS + 75_000 - started);
        assert_eq!(b.state.turn_time(), Some(expected), "opened mid-turn");
        assert!(b.rule().contains("1m"), "{:?}", b.rule());
        // Reading the log again keeps the start the record wrote.
        assert!(b.reload());
        assert_eq!(b.state.turn_time(), Some(expected), "reloaded mid-turn");
        go.send(()).unwrap();
        a.idle();
        drop(b);
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn a_view_shows_and_cancels_another_views_work_not_its_idle_lifetime_lock() {
        let (peer, arrived, go) = held(vec![text("one"), text("two")], 1);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        b.shown();
        assert_eq!(b.state.activity, None);
        assert!(busy(&path));
        a.key("two");
        arrived.recv_timeout(HANG).unwrap();
        assert!(b.follow() && b.state.activity.is_some());
        b.state.local.width = 60;
        b.clock.advance(Duration::from_secs(75));
        let phase = b.rule();
        assert!(phase.contains("1m15s"), "{phase:?}");
        let live: Vec<String> = b.state.tail().iter().map(crate::line::Line::text).collect();
        assert!(!live.iter().any(|row| row.contains("1m15s")), "{live:?}");
        // It cancels that work through the same owner.
        b.cancel();
        assert_eq!(b.state.activity, Some("cancelling"));
        go.send(()).unwrap();
        b.idle();
        b.settled();
        assert!(!b.state.following && busy(&path));
        assert!(!session::list::inventory(&sessions, 8).unwrap().entries[0].busy);
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn a_failed_follow_keeps_the_length_so_the_next_prompt_is_checked() {
        // Keep accepting until definitive refusal, so an extra attempt
        // cannot hide behind the first reply closing the listener.
        let peer = Peer::serve(2, |_, stream| {
            let _ = stream.write_all(&text("one"));
        });
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let log = a.path.join(session::LOG);
        let seen = fs::metadata(&log).unwrap().len();
        // A damaged line from another program: this view cannot read on, and
        // says so once.
        let mut damage = fs::OpenOptions::new().append(true).open(&log).unwrap();
        damage.write_all(b"not a record\n").unwrap();
        assert!(a.follow());
        assert!(a.shown().contains("the log can no longer be followed"));
        assert_eq!(a.worker.as_ref().unwrap().seen(), seen);
        assert!(!a.follow());
        // The log then differs from what this view read, and goes on from
        // its last whole record. The prompt is refused, not answered.
        cut(&log, seen);
        let mut taken = a.settings();
        taken.name = Some("shared".into());
        a.write(Record::Settings(taken));
        let before = fs::read(&log).unwrap();
        let shown = a.enter("two");
        assert!(shown.contains("SessionChanged"), "{shown}");
        assert_eq!(a.state.prompt.text, "two");
        assert_eq!(fs::read(&log).unwrap(), before, "refusal writes nothing");
        assert_eq!(peer.stop().len(), 1, "the refused prompt starts no attempt");
    }

    #[test]
    fn a_log_that_vanishes_is_read_whole_and_noted_once() {
        let peer = Peer::serve(2, |_, stream| {
            let _ = stream.write_all(&text("one"));
        });
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        b.follow();
        b.shown();
        let seen = b.worker.as_ref().unwrap().seen();
        fs::remove_dir_all(&path).unwrap();
        assert!(b.follow());
        let shown = b.shown();
        assert!(
            shown.contains("the log can no longer be followed"),
            "{shown}"
        );
        assert!(!b.follow());
        assert_eq!(b.shown(), "");
        assert_eq!(b.worker.as_ref().unwrap().seen(), seen);
        // A prompt is refused, and starts no session in its place.
        let shown = b.enter("two");
        assert!(shown.contains("SessionChanged"), "{shown}");
        assert_eq!(b.state.prompt.text, "two");
        assert!(!path.exists());
        assert_eq!(peer.stop().len(), 1, "the refused prompt starts no attempt");
    }

    #[test]
    fn a_view_records_only_the_settings_changed_in_it() {
        let peer = Peer::start(vec![text("one")]);
        let (_tmp, config, sessions) = setup(&peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        // A change made here before this view read another's goes over it,
        // and a rewind of what it did not show is refused.
        b.enter("/effort low");
        let mut shown = a.enter("/rewind 1");
        assert!(shown.contains("SessionChanged"));
        shown += &a.enter("/name shared");
        let logged = settings(&path);
        assert_eq!([&logged["name"], &logged["effort"]], ["shared", "low"]);
        // The change the other view made reached this one, and its own came
        // after the reading of it.
        assert!(shown.contains("effort low"), "{shown}");
        assert!(b.follow());
        assert_eq!(b.name.as_deref(), Some("shared"));
        // A profile this view cannot take is never written back: not on
        // quit, which settles, nor with a change made here.
        let mut gone = a.settings();
        gone.profile = "gone".into();
        a.write(Record::Settings(gone));
        assert!(a.follow());
        assert!(a.shown().contains("profile gone not followed"));
        a.settle();
        assert_eq!(settings(&path)["profile"], "gone");
        a.enter("/name other");
        let logged = settings(&path);
        assert_eq!([&logged["profile"], &logged["name"]], ["gone", "other"]);
        assert_eq!(peer.finish().len(), 1);
    }

    /// The user adds `shot.png` from the working directory in the editor,
    /// under a block `look` of their own, and the view follows the edit.
    fn look(ui: &mut Ui<'_>) -> Media {
        let history = session::history(&ui.path, &cancel::CANCELLED).unwrap();
        let (cwd, kinds) = (&ui.state.host.cwd, &ui.cfg.profile.media);
        let media = attach("shot.png", cwd, kinds, &ui.path).unwrap();
        let mut look = Message::text(Role::User, "look".into());
        look.files = vec![media.clone()];
        let mut entries: Vec<_> = (0..history.messages.len()).map(Entry::Keep).collect();
        entries.push(Entry::New(Box::new(look)));
        let owner = ui.worker.as_ref().unwrap().owner();
        let facts = owner.facts().settled().unwrap();
        owner.edit(&facts, Some(entries), None).unwrap();
        assert!(ui.follow());
        media
    }
    #[test]
    fn an_attached_file_is_input_by_its_name_and_previews_check_it_without_writes() {
        let tmp = tempdir();
        let command = format!("cmp - {}/shot.png && echo same", tmp.path().display());
        let arguments = json!({"command": command, "load": "shot.png"});
        let call = json!({"index":0,"id":"read","type":"function",
            "function":{"name":"shell","arguments":arguments.to_string()}});
        let delta = json!({"content": "", "tool_calls": [call]});
        let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"tool_calls"}]});
        let read = response(&(events(&[choice]) + "data: [DONE]\n\n"));
        let peer = Peer::start(vec![text("one"), read, text("two")]);
        // The command runs through the POSIX shell, as the binary fixtures do.
        let extra = json!({"policy": {"shell": "allow"}, "media": ["image/png"],
            "shell": "printf '%s\\n' /bin/sh -c"});
        let (config, sessions) = config_in(tmp.path(), &peer.url, extra);
        set(&config, "other.media", json!(["image/jpeg"]));
        fs::write(tmp.path().join("shot.png"), png()).unwrap();
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.state.host.cwd = tmp.path().to_owned();
        ui.enter("hi");
        let media = look(&mut ui);
        ui.shown();
        // A profile preview checks the files it would send, and neither
        // writes nor asks, nor names where they are.
        let log = ui.path.join(session::LOG);
        let root = tmp.path().display().to_string();
        let preview = |ui: &mut Ui<'_>, profile: &str, error: &str| {
            let before = fs::read(&log).unwrap();
            let profiles = ui.list("/profile");
            let row = profiles.iter().find(|line| line.contains(profile)).unwrap();
            assert!(row.contains(error) && !row.contains(&root), "{profiles:?}");
            assert_eq!(fs::read(&log).unwrap(), before);
        };
        preview(&mut ui, "other", "cannot send: UnsupportedMedia");
        let before = fs::read(&log).unwrap();
        assert_eq!(ui.enter("/profile other"), "");
        assert!(ui.state.question().is_some());
        ui.press(Code::Esc);
        assert_eq!(fs::read(&log).unwrap(), before);
        // A command takes the file as its input by its name.
        ui.enter("compare it");
        fs::remove_file(ui.path.join(media.file())).unwrap();
        preview(&mut ui, "fixture", "cannot send: MissingMedia");
        let requests = peer.finish();
        assert_eq!(requests.len(), 3);
        assert!(body(&requests[2]).contains(r#""content":"exit 0\n\nsame\n""#));
    }

    /// A session log at `path` of `turns` prompts `q{n}`, each answered with
    /// `answer(n)`, past its header and frame; its length.
    fn long_log(path: &Path, turns: usize, answer: impl Fn(usize) -> String) -> u64 {
        let (mut log, rec) = (
            state::tests::started(path, &["/bin/sh", "-c"]),
            state::tests::rec,
        );
        for n in 0..turns {
            log.append(rec(Role::User, &format!("q{n}"))).unwrap();
            log.append(rec(Role::Assistant, &answer(n))).unwrap();
        }
        log.bytes()
    }
    fn view(window: Option<usize>) -> State {
        let mut state = State::new(Meta::default(), Host::default(), Clock::test(None));
        state.local.width = 40;
        state.core.window = window.unwrap_or(state.core.window);
        state
    }
    /// Reads `begin..end` of the log at `path` into `view` as the reader scrolling
    /// up does, and gives where the rows it gave start, if it gave any.
    fn back(path: &Path, view: &mut State, begin: u64, end: u64) -> Option<u64> {
        let rows = backfilled(path, view, begin, end).unwrap();
        let at = rows.as_ref().map(|(at, _)| *at);
        match rows {
            Some((at, rows)) => view.core.prepend(rows, at),
            None => view.core.retract(begin),
        }
        at
    }
    fn texts(view: &State) -> Vec<String> {
        view.core.body.iter().map(Row::text).collect()
    }
    #[test]
    fn a_backfilled_row_equals_the_row_a_replay_builds() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let end = long_log(&path, 12, |n| {
            format!(
                "## a{n}\n\n- one\n- tw`o`\n\n| a | b |\n|---|---|\n| 1 | {n} |\n\n```rust\nlet x = {n};\n```\n"
            )
        });
        let mut window = view(None);
        // The whole log, as a replay reads it.
        let whole: Vec<Record> = (session::range(&path, 0, end).unwrap().into_iter())
            .map(|(_, record)| record)
            .collect();
        let folded = state::tests::folded(&window.view.core, &whole).body;
        let expected: Vec<String> = folded.iter().map(Row::text).collect();
        // The same log read back in 4 KiB chunks, as the reader scrolling to
        // the top reads it, and joined as the window joins them.
        let mut at = end;
        while at > 0 {
            let begin = at.saturating_sub(4096);
            at = back(&path, &mut window, begin, at).unwrap_or(begin);
        }
        assert_eq!(texts(&window), expected);
    }
    #[test]
    fn a_session_longer_than_the_row_budget_scrolls_to_its_first_prompt() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let end = long_log(&path, 60, |n| format!("a{n} {}", "x".repeat(240)));
        // The view as it opens: the newest rows, folded, at a budget far
        // under the session's size.
        let mut window = view(Some(4096));
        let has = |window: &State, text: &str| texts(window).iter().any(|row| row == text);
        assert!(back(&path, &mut window, end - 4096, end).is_some());
        assert!(window.core.body_bytes <= 4096);
        let newest = "the latest seed contains the newest prompt";
        assert!(has(&window, "q59"), "{newest}");
        // The reader at the oldest row kept asks for more, and the view reads the log back
        // a chunk at a time until the session's first prompt is in it, keeping no more than
        // the budget.
        while window.core.start() > 0 {
            let end = window.core.start();
            back(&path, &mut window, end.saturating_sub(4096), end);
            assert!(
                window.core.start() < end,
                "readback must advance its source seam"
            );
            assert!(window.core.body_bytes <= 4096);
        }
        assert_eq!(texts(&window).first().map(String::as_str), Some("q0"));
        assert!(
            !has(&window, "q59"),
            "bounded older readback evicts the newer edge"
        );
        let replay = "the missing newer edge requires replay";
        assert!(window.core.detached, "{replay}");
        // Restore latest from the same source before accepting new rows;
        // changing a local detached flag would not materialize that edge.
        window.core.reset_transcript();
        assert!(back(&path, &mut window, end - 4096, end).is_some());
        assert!(!window.core.detached && window.core.body_bytes <= 4096);
        assert!(
            has(&window, "q59") && !has(&window, "q0"),
            "source replay restores the newest prompt"
        );
        // The rows the log gave while the session ran are bounded by the
        // budget, the newest kept: the oldest leave first.
        for n in 0..200 {
            let row = Line::raw(line::Style::Plain, format!("row {n} {:60}", ""));
            window.core.row(row);
        }
        assert!(window.core.body_bytes <= 4096);
        let held = texts(&window);
        let kept: usize = held.iter().map(String::len).sum();
        assert!(kept <= 4096 + 61, "the view held {kept} bytes");
        let newest = held.iter().any(|row| row.starts_with("row 199 "));
        assert!(newest, "the newest row left");
        // Rows that leave say so, once, in a note above what is left.
        assert!(!held.iter().any(|row| row.ends_with("left this view")));
        let note = window.core.earlier().expect("a note says rows left").text();
        assert!(note.ends_with("earlier rows left this view"), "{note}");
    }
}

#[cfg(test)]
mod physical_acceptance {
    use super::*;
    use lh_host::session::physical::measured::Observer;
    use serde_json::json;
    use std::io::Write;

    const FINAL_ROW: &str = "DENSE-ATTACH-COMPLETED-TAIL";

    /// Independent dense fixture: not a generated copy of the implementation's
    /// row/fold/window output. The first prompt and completed tail are literal.
    fn dense(root: &Path, mib: usize) -> (Config, PathBuf, u64) {
        let config = root.join("config.json");
        let endpoint = "http://127.0.0.1:1/model";
        let profile = json!({"endpoint": endpoint, "model": "fixture"});
        lh_testkit::write(&config, lh_testkit::config(profile));
        let cfg = Config::load(&config, None).unwrap();
        let path = root.join("sessions/dense");
        file::create_dir(&path).unwrap();
        let dir = Directory::open(&path).unwrap();
        let mut file = std::io::BufWriter::new(dir.file(session::LOG, file::Open::New).unwrap());
        let encode = |record| [serde_json::to_vec(&record).unwrap(), b"\n".to_vec()].concat();
        let mut append = |bytes: &[u8]| file.write_all(bytes).unwrap();
        let head = [
            json!({"type":"session","version":16,"shell":["/bin/sh","-c"],"created_ms":1}),
            json!({"type":"frame","endpoint":endpoint,"wire":"chat_completions",
                "model":"fixture","instructions":"private","tools":[]}),
            json!({"type":"settings","profile":"fixture"}),
        ];
        for record in head {
            append(&encode(record));
        }
        let body = "dense visible row é😀\n".repeat(24_000);
        // Reuse identical fixture bytes, not a rendered or parsed product oracle.
        let said = |content| {
            encode(json!({"type":"message","message":{"role":"assistant","content":content}}))
        };
        let (answer, last) = (said(body.clone()), said(format!("{body}\n{FINAL_ROW}\n")));
        for turn in 0..mib * 2 {
            let prompt = match turn {
                0 => "FIRST PROMPT".into(),
                _ => format!("prompt {turn}"),
            };
            append(&encode(json!({"type":"started","at_ms":turn+1})));
            let user = json!({"type":"message","message":{"role":"user","content": prompt}});
            append(&encode(user));
            // Keep the complete dense final message: its unique tail is not
            // a separate cheap record that could hide an incomplete replay.
            append([&answer, &last][usize::from(mib == 20 && turn + 1 == mib * 2)]);
            append(&encode(json!({"type":"done","outcome":"completed","ms":1})));
        }
        file.flush().unwrap();
        let bytes = file.get_ref().metadata().unwrap().len();
        assert!(bytes >= mib as u64 * 1024 * 1024);
        (cfg, path, bytes)
    }
    fn ends(rows: impl IntoIterator<Item = String>) -> bool {
        rows.into_iter().any(|row| row.contains(FINAL_ROW))
    }
    #[test]
    #[ignore = "physical acceptance, not a gate"]
    fn dense20mib_warm_native_attach_counts_all_reads_through_completed_seed() {
        let root = lh_testkit::tempdir();
        let (cfg, path, bytes) = dense(root.path(), 20);
        let sessions = root.path().join("sessions");
        file::create_file(&path.join(session::list::SEEN), b"0").unwrap();
        let observed = Observer::new(&sessions);
        lh_runtime::testing_maintenance(root.path(), |maintain| {
            // Begin before the real profile inspection, and force the eviction
            // boundary that discards its cold fold.
            let clock = Clock::test(None);
            let resumed = view::resume(&cfg.path, &path, &sessions, None, false, clock, START);
            let (cfg, inspection) = resumed.unwrap().unwrap();
            maintain();
            assert_eq!(observed.counts().validation, bytes);
            let warm = Observer::new(&sessions);
            let mut ui = Ui::new(cfg.clone(), &cfg.path, &sessions, Clock::test(None)).unwrap();
            ui.state.prompt.set("draft survives".into());
            let opened = ui.prepare(cfg.clone(), path.clone(), None).unwrap();
            drop(inspection); // the real prepared attachment now owns the view
            maintain();
            assert_eq!(opened.seen, bytes, "all seed fragments materialized");
            let body = || opened.core.body.iter().map(Row::text);
            assert!(body().any(|row| row.contains("dense visible row")));
            assert!(
                ends(body()),
                "completed preparation must retain the literal final row"
            );
            assert!(opened.core.body_bytes <= 4 * 1024 * 1024);
            assert!(opened.core.row_metadata_bytes() <= 4 * 1024 * 1024);
            let wake = Wake::new().unwrap();
            let (client, seen) = (opened.client.clone(), Some(opened.seen));
            let tested = Clock::test(None);
            let worker = Worker::attached(client, &path, &sessions, seen, tested, wake.clone());
            ui.worker = Some(worker.unwrap());
            ui.adopt(opened);
            let adopted = "adoption must retain the literal final row";
            assert!(ends(ui.state.core.body.iter().map(Row::text)), "{adopted}");
            assert_eq!(ui.state.prompt.text, "draft survives");
            let seen = std::fs::read_to_string(path.join(session::list::SEEN)).unwrap();
            assert_eq!(seen, bytes.to_string());
            let frame = ui.state.frame(80, 24);
            assert!(
                ends(frame.rows.iter().map(Line::text)),
                "the adopted native frame must show the literal final row"
            );
            let worker = ui.worker.as_mut().unwrap();
            let ticket = worker.fresh().unwrap();
            let clock = Clock::default();
            let end = clock.now() + lh_testkit::HANG;
            let mut accounting = false;
            let mut take = |worker: &mut Worker| {
                while let Ok(message) = worker.next() {
                    match message {
                        Message::Spending(total, children) => {
                            assert!(children.is_empty(), "fixture has no descendants");
                            let spent = (total.prompt, total.completion, total.cost_usd);
                            assert_eq!(spent, (0, 0, 0.0));
                            accounting = true;
                        }
                        Message::Failed(error) => panic!("worker failed: {error:?}"),
                        Message::Lost(_) => panic!("worker lost attachment"),
                        _ => {}
                    }
                }
            };
            loop {
                // Clear stale nudges before checking the round; a later completion
                // either satisfies the predicate or leaves this wake readable.
                wake.wait_on(&[], Some(Duration::ZERO));
                take(worker);
                if worker.rounds() >= ticket {
                    break;
                }
                assert!(
                    clock.now() < end,
                    "exact worker accounting round did not complete"
                );
                wake.wait_on(&[], Some(end.saturating_duration_since(clock.now())));
            }
            // A timeout is NOT evidence. Require the expected actual message,
            // including if it was queued just before the round barrier moved.
            take(worker);
            assert!(
                accounting,
                "completed pass must deliver its initial Spending facts"
            );
            ui.worker.take();
            assert_eq!(warm.counts().validation, 0);
            let reads = warm.counts();
            let bound = 4 * 1024 * 1024 + 512 * 1024;
            assert!(
                reads.views() <= bound,
                "physical resume/prepare/worker reads: {reads:?}"
            );
            assert_eq!(observed.counts().validation, bytes);
        });
    }
    #[test]
    #[ignore = "physical acceptance, not a gate"]
    fn dense8mib_native_older_traversal_reaches_first_prompt_and_latest_restores_from_owner() {
        let root = lh_testkit::tempdir();
        let (cfg, path, _) = dense(root.path(), 8);
        let sessions = root.path().join("sessions");
        lh_runtime::testing(root.path(), || {
            let clock = Clock::test(None);
            let client = lh_host::client::Client::open(&cfg, &path, &sessions, None, clock, START);
            let client = client.unwrap();
            let mut state = State::new(Meta::default(), Host::default(), Clock::test(None));
            state.core.window = 256 * 1024;
            let head = client.seed().settled().unwrap().head;
            state.replay_owner(&client, head, None).unwrap();
            let origin = |state: &State| state.core.origin().unwrap().position();
            let first = |state: &State| state.body.iter().any(|row| row.text() == "FIRST PROMPT");
            let latest = origin(&state);
            let observed = Observer::new(&sessions);
            for _ in 0..1024 {
                if first(&state) {
                    break;
                }
                let before = origin(&state);
                assert!(state.page_owner(&client, false).unwrap());
                let after = origin(&state);
                assert!(
                    after < before,
                    "every completed source interval moves backward: {after:?} >= {before:?}"
                );
                assert!(state.body_bytes <= 256 * 1024);
                assert!(state.core.row_metadata_bytes() <= 4 * 1024 * 1024);
            }
            assert!(first(&state));
            assert_eq!(observed.counts().validation, 0);
            assert_eq!(
                observed.counts().views(),
                0,
                "owner readback never scans the journal again"
            );
            assert!(state.core.detached);
            let head = client.seed().settled().unwrap().head;
            state.replay_owner(&client, head, None).unwrap();
            assert_eq!(origin(&state), latest);
            assert!(!state.core.detached);
        });
    }
}
