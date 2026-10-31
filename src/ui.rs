//! The terminal UI, on the alternate screen: the transcript from the top down,
//! and the input with the status line under its last row.
mod canvas;
mod edit;
mod input;
mod line;
mod palette;
mod snippet;
mod state;
mod terminal;
mod worker;

pub use palette::Env as ColorEnv;
pub use state::Meta as MetaFacts;
pub use terminal::require_terminal;

use crate::turn::{self, Task};
use lh_core::{
    argv::Argv,
    error::{Error, Result},
    media::Media,
};
use lh_host::{
    cancel,
    client::Stop,
    clock::{Clock, Wake},
    config::{Config, Paths},
    error::PathLabel,
    executor,
    file::{self, Directory},
    media::{self, Store},
    session,
};

use input::{Code, Input, Key};
use lh_core::{command::Command, error::Class};
use lh_core::{
    history::History,
    record::Entry,
    record::Frame,
    record::Record,
    record::Settings,
    wire::{Effort, Wire},
};
use lh_front::pick::{Item, Kind, Pick};
use line::{Line, Row, RowKind, plural};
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

/// Where a thread other than the UI's panicked, for after the terminal is
/// restored.
static PANICKED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Sessions `/session` lists. Older ones are counted, not read.
const SESSION_LIMIT: usize = 64;
/// The log bytes one read back covers.
const BACKFILL: u64 = 2 * 1024 * 1024;
/// How often a view looks whether another process still holds the turn it
/// follows: nothing tells it.
const FOLLOW: Duration = Duration::from_millis(250);
/// How often a view whose runtime went away tries a new one.
const RETRY: Duration = Duration::from_secs(1);

/// The rows the log's `[begin, end)` slice builds, and the offset they began
/// at, or `None` when the slice holds no message and shows nothing.
///
/// A slice starts at a message: folded from anywhere else, its first row would
/// be built differently than the whole log's fold builds it, a fence, a list,
/// or a table carrying over the cut. The rows before that message are read and
/// dropped. The blank row a message puts before it belongs to the slice it
/// opens, and reaches back over the one before it, so two slices meet with the
/// one blank row a whole fold leaves.
fn backfilled(path: &Path, state: &State, begin: u64, end: u64) -> Result<Option<(u64, Vec<Row>)>> {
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
    let mut rows = state.fold(&folded);
    if rows.is_empty() {
        return Ok(None);
    }
    // The first row of the session has nothing above it to be set apart from.
    if begin > 0 {
        rows.insert(0, Row::new(0, RowKind::Paragraph, Line(Vec::new())));
    }
    Ok(Some((at, rows)))
}
/// Stops a running snippet.
const CTRL_C: Key = Key {
    control: true,
    ..Key::new(Code::Char('c'))
};

/// The launcher as one row shows it: its words, shell-quoted, one after the
/// next.
fn launcher_line(argv: &Argv) -> String {
    (argv.words().iter())
        .map(|word| lh_core::text::shell_word(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the user changed here in what the model sees, still to be recorded:
/// the whole frame the config makes, or only its effort or instructions over
/// the newest frame in the log, so what another view recorded stays.
#[derive(Default)]
struct Reframe {
    whole: bool,
    effort: Option<Effort>,
    instructions: Option<String>,
}
impl Reframe {
    fn pending(&self) -> bool {
        self.whole || self.effort.is_some() || self.instructions.is_some()
    }
    /// The frame to record over `history`, with `cfg` for a whole one.
    fn frame(&self, cfg: &Config, history: &History) -> Frame {
        let mut frame = match (&history.frame, self.whole) {
            (Some(frame), false) => frame.clone(),
            _ => lh_host::config::frame(cfg, &history.messages),
        };
        if let Some(effort) = self.effort {
            frame.effort = Some(effort);
        }
        if let Some(instructions) = &self.instructions {
            frame.instructions.clone_from(instructions);
        }
        frame
    }
}

/// A session checked and read, ready to become the current one.
struct Opened {
    cfg: Config,
    path: PathBuf,
    existing: bool,
    history: lh_core::history::History,
    /// The log length the replay showed: where the reader goes on from.
    seen: u64,
    name: Option<String>,
}

struct Ui<'a> {
    cfg: Config,
    config_path: &'a Path,
    sessions: &'a Path,
    /// The session's name. Like the profile and effort, it is a setting:
    /// recorded in the log, never sent.
    name: Option<String>,
    /// The settings as last recorded or taken from the log: what differs
    /// now is the user's change here, still to be recorded.
    settled: Option<Settings>,
    /// Questions that came while the terminal was lent: asked once it is
    /// back, unless resolved or their run finished meanwhile.
    asked: Vec<lh_core::authority::Question>,
    /// What the user changed here in the frame, still to be recorded.
    reframe: Reframe,
    /// Instructions edited with ctrl-g, here or in another view: this
    /// session's own until it applies the config or another opens.
    instructions: Option<String>,
    /// The launcher the session's commands run through, once `/environment`
    /// or a profile switch changed it from the header's.
    launcher: Option<Argv>,
    path: PathBuf,
    /// The log could not be read whole. Noted once; reads go on each tick.
    lost: bool,
    /// How many messages about the log's content this view applied: tests
    /// read it to tell a reader that took something from one that did not.
    #[cfg(test)]
    taken: usize,
    state: State,
    worker: Option<Worker>,
    /// What the loop sleeps on beside its keys: the worker pokes it once it
    /// posted what changed, and a resize pokes it too.
    wake: Arc<Wake>,
    /// The log length this view showed when its runtime went away, and when
    /// it next tries a new one.
    detached: Option<(u64, Instant)>,
    /// The first `open` is the startup line on stdout; later ones are notes.
    opened: bool,
    clock: Clock,
    /// What NO_COLOR and COLORTERM ask, read once as the UI starts.
    env: palette::Env,
}

/// `cfg.effort`, if any, is kept across profile switches; `name` is the one
/// given on the command line, recorded as the session opens (or as it is
/// created, if it does not exist yet); `prompt` is sent as the UI starts, as
/// if typed.
pub fn run(
    cfg: Config,
    config_path: &Path,
    paths: &Paths,
    selected: Option<&Path>,
    name: Option<String>,
    prompt: Option<String>,
    clock: Clock,
) -> Result<()> {
    let path = match selected {
        Some(path) => lh_host::file::absolute(path)?,
        None => session::fresh(&paths.sessions)?,
    };
    let mut ui = Ui::new(cfg.clone(), config_path, &paths.sessions, clock)?;
    // Check the session and prompts before raw mode, even before the first
    // prompt.
    ui.open(cfg, path, name)?;
    // The hook is process-wide; this executable owns its UI. A panic on the
    // UI's own thread restores the terminal and names where it happened. One
    // on another thread leaves the UI running: its joiner fails by name, and
    // the place is printed once the terminal is back.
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
                let mut noted = PANICKED.lock().unwrap_or_else(|e| e.into_inner());
                noted.get_or_insert(format!("lh: InternalFailure in {name}{place}"));
            }
        }
    }));
    let result = ui.terminal(prompt);
    drop(std::panic::take_hook());
    let noted = PANICKED.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(noted) = noted {
        eprintln!("{noted}");
    }
    // Nothing sent means nothing saved: name only a session that exists.
    let summary = if ui.path.exists() {
        let command = ui.resume_command(&paths.config);
        lh_host::output::text(&mut io::stdout(), &format!("Resume: {command}\n"))
    } else {
        Ok(())
    };
    result?;
    summary
}
/// A file the user adds in the editor: `path` from `cwd`, checked as a view
/// call's stdout is, stored in the session at `session`, and named by its
/// base name.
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
/// The item to step to among `open`, the sessions that run or finished
/// unseen, from `here`, the one this view shows: the next, or the one before,
/// wrapping round. `None` when that is the only such session, and the first or
/// the last when this view shows none of them.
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

/// `note`, then what it does to the provider's cache, if anything.
fn noted(note: String, cache: Option<String>) -> String {
    match cache {
        Some(cache) => format!("{note}; {cache}"),
        None => note,
    }
}

impl<'a> Ui<'a> {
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
            asked: Vec::new(),
            reframe: Reframe::default(),
            instructions: None,
            launcher: None,
            path: PathBuf::new(),
            lost: false,
            #[cfg(test)]
            taken: 0,
            state,
            worker: None,
            wake: Wake::new()?,
            detached: None,
            opened: false,
            clock,
        })
    }
    /// Make `cfg` the config, with the keys it binds.
    fn use_config(&mut self, mut cfg: Config) {
        // A config read again keeps this process's `--auto`: only the user
        // who passed it can lift it.
        cfg.auto = self.cfg.auto;
        Self::bound(&mut self.state, &cfg);
        self.cfg = cfg;
    }
    /// The keys this view answers to and the other names its commands
    /// answer to: the config's own, read once it changes.
    fn bound(state: &mut State, cfg: &Config) {
        state.keys = cfg.ui.keys.clone();
        state.core.aliases = cfg.ui.commands.clone();
    }
    /// What the banner and the status line show of this session: its name,
    /// the profile facts, and the launcher its commands run through.
    fn meta(&self) -> (Meta, Host) {
        let mut head = vec![self.cfg.name.clone()];
        if let Some(effort) = (self.cfg.reasoning_effort()).filter(|e| *e != Effort::Default) {
            head.push(effort.label().into());
        }
        let meta = Meta {
            name: self.name.clone(),
            // One status part: spaces, not the ` · ` between parts.
            head: head.join(" "),
            // The line measures against the compaction threshold, not the
            // model's window: that is the number the user acts on.
            compact_at: self.cfg.profile.compact_threshold.map(|n| n.0.into()),
            http: self.cfg.file.allow_http,
            cost: self.cfg.profile.cost.is_some(),
            notify: self.cfg.ui.notify,
            id: session::id::id(self.sessions, &self.path),
            environment: launcher_line(&self.launcher_in_effect()),
            auto: self.cfg.auto,
            // The terminal keeps the colours it draws; a page reads the meta.
            colors: None,
        };
        let host = Host {
            snippets: self.cfg.ui.snippets.clone(),
            // Local files a prompt names resolve against lh's own directory,
            // which is the one a spawned command inherits.
            cwd: std::env::current_dir().unwrap_or_default(),
            home: std::env::var_os("HOME").map(PathBuf::from),
            // Set by tmux itself in every pane it runs.
            tmux: std::env::var_os("TMUX").is_some(),
        };
        (meta, host)
    }
    /// The command that reopens this session; it keeps its own profile and
    /// model.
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
    /// The config's colors as this terminal draws them, with this session's
    /// accent from its pool: the session's id is the seed, so the color is
    /// the same in every view and every rerun.
    fn colors(&self) -> Drawn {
        self.env.colors(&self.cfg.ui.colors, &self.state.meta.id)
    }
    fn terminal(&mut self, prompt: Option<String>) -> Result<()> {
        let mut term = Terminal::enter(self.colors())?;
        let _resize = cancel::Resize::install(self.wake.fd())?;
        let sent = prompt.map_or(Ok(false), |text| self.act(Action::Send(text), &mut term));
        let result = sent.and_then(|_| self.interact(&mut term));
        // Transfer deferred settings while the view still has its connection;
        // then detach without cancelling the accepted turn.
        self.settle();
        self.worker = None;
        term.close();
        result
    }
    /// Read the log older than the rows the view kept, fold it into rows the
    /// way a replay would, and put them in front of the ones it has, so
    /// scrolling back reaches the session's first row (D19).
    fn backfill(&mut self) -> Result<()> {
        loop {
            let end = self.state.core.start();
            if end == 0 {
                self.state.core.done();
                return Ok(());
            }
            let begin = end.saturating_sub(BACKFILL);
            match backfilled(&self.path, &self.state, begin, end)? {
                Some((at, rows)) => {
                    self.state.core.prepend(rows, at);
                    return Ok(());
                }
                // Nothing to show in this chunk: the read goes on before it.
                None => self.state.core.retract(begin),
            }
        }
    }
    /// Show the log's newest records again, as a replay does, which is how a
    /// new width finds the rows it reflowed.
    fn relaid(&mut self) -> Result<()> {
        // Before the first turn there is no session directory to read, and the
        // screen a program left is all there was to replace.
        if !self.path.exists() {
            return Ok(());
        }
        let (history, follow) = session::follow_all(&self.path, &cancel::CANCELLED)?;
        self.state.replay(&history);
        if let Some(worker) = &self.worker {
            worker.rendered(Some(follow.bytes()));
        }
        Ok(())
    }
    fn interact(&mut self, term: &mut Terminal) -> Result<()> {
        let mut dirty = true;
        // The running turn's seconds and spinner step, redrawn as either changes.
        let mut tick = None;
        loop {
            cancel::check(&cancel::CANCELLED)?;
            // The rows this tick adds began at the log length it read from:
            // a read back continues where the oldest of them started.
            dirty |= self.drain(Some(term))?;
            dirty |= self.released();
            // A change the turn deferred applies as soon as this view learns
            // the turn is over, whatever ended it.
            if !self.working() {
                self.settle();
            }
            // A resize moves the rows a reflow put elsewhere; the next draw
            // writes every row again at the new width.
            dirty |= term.resized()?;
            let now = self.state.tick();
            dirty |= std::mem::replace(&mut tick, now) != now;
            if dirty {
                term.draw(&mut self.state)?;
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
            let Some(input) = term.keys.wait(&self.wake, self.sleep())? else {
                continue;
            };
            dirty = true;
            let action = match input {
                // A question that waits takes a key or a paste first; what
                // it does not take goes where it would without one.
                Input::Key(_) | Input::Paste(_) => self.state.press(&input, self.clock.now()),
                // A drag holds the cells it crossed: the selection a press
                // on a row with no target began.
                Input::Mouse(mouse) if mouse.code == Code::Drag => {
                    self.state.local.drag(&mouse);
                    Action::None
                }
                Input::Mouse(mouse) if mouse.code == Code::Release => {
                    self.copy(term);
                    Action::None
                }
                Input::Mouse(mouse) => match self.state.mouse(&mouse, self.clock.now()) {
                    Some(action) => action,
                    // A press a target took, without an action of its own:
                    // the row is the target's, so nothing is selected.
                    None if self
                        .state
                        .hit(mouse.column, mouse.row, self.state.local.height)
                        .is_some() =>
                    {
                        Action::None
                    }
                    // A press nothing took acts on the transcript row it
                    // landed on (a call's row opens the file its output went
                    // to), and one that finds nothing there selects the cells
                    // the drag will cross.
                    None => {
                        // A row of the pinned block has no row id, so a press
                        // there is a target's, never a call's.
                        let action = match mouse.code {
                            Code::Click => self.state.row_click(mouse.row),
                            _ => Action::None,
                        };
                        match action {
                            Action::None if mouse.code == Code::Click => {
                                self.state.local.hold(&mouse);
                                Action::None
                            }
                            action => action,
                        }
                    }
                },
            };
            if self.act(action, term)? {
                return Ok(());
            }
        }
    }
    /// Do what a key asked for. True to exit.
    fn act(&mut self, action: Action, term: &mut Terminal) -> Result<bool> {
        match action {
            Action::None => {}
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
                            (_, Class::Uncertain) => {
                                "may have been sent; check the transcript before sending again"
                            }
                            _ => "the prompt is back",
                        });
                    }
                }
            }
            Action::SendNow => {
                let result = self
                    .worker
                    .as_ref()
                    .ok_or(Error::new("RuntimeUnavailable"))
                    .and_then(Worker::send_now);
                match result {
                    Ok(true) => {
                        self.state.model_stopped();
                        self.state.activity = Some("interrupting");
                        self.state.answered();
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
            Action::Relay => {}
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
                    .worker
                    .as_ref()
                    .ok_or(Error::new("RuntimeUnavailable"))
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
    /// What the executable snippet at `path` prints: run locally, never
    /// through the environment, in lh's own directory with the commands'
    /// variables and time limit.
    /// A turn goes on meanwhile; Ctrl-C stops the snippet.
    fn output(&mut self, path: &Path, limit: usize, term: &mut Terminal) -> Result<Vec<u8>> {
        let mut command = std::process::Command::new(path);
        command.env_clear();
        command.envs(lh_host::executor::scrub(&self.cfg.variables, &[], None));
        let timeout = Duration::from_secs(self.cfg.file.command_timeout_s.0.into());
        let (flag, clock) = (&cancel::Flag::new(false), self.clock.clone());
        self.state.message = "running the snippet; Ctrl-C stops it".into();
        term.draw(&mut self.state)?;
        std::thread::scope(|scope| {
            let bounds = (limit, timeout);
            let run = scope
                .spawn(move || executor::output(command, bounds, "SnippetFailed", flag, &clock));
            let mut fault = None;
            while !run.is_finished() {
                if fault.is_none()
                    && let Err(error) = self.follow_lent()
                {
                    fault = Some(error);
                }
                let key = term.keys.read(Duration::ZERO);
                let stop = key.map_or(true, |key| key == Some(Input::Key(CTRL_C)));
                if stop || fault.is_some() || cancel::check(&cancel::CANCELLED).is_err() {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            let output = run.join().unwrap_or(Err(Error::new("SnippetFailed")));
            fault.map_or(output, Err)
        })
    }
    /// Wait a little for the reader and fold what it posted, with nothing
    /// painted. False when there is no reader to wait for.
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
        worker.start(&self.cfg, task, seen)?;
        self.state.activity = Some("working");
        self.state.since = Some(self.clock.moment_at(worker.started));
        Ok(())
    }
    /// Read the config again before a turn: what it says applies at once,
    /// but for the frame, which stays the session's until applied. One that
    /// cannot be read leaves the last.
    fn refresh(&mut self) {
        let fresh = Config::load(self.config_path, Some(&self.cfg.name))
            .and_then(|cfg| turn::continued(cfg, self.cfg.effort));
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
            Some(Ok(Some(Stop::Stopped))) => {
                self.state.model_stopped();
                self.state.activity = Some("cancelling");
            }
            Some(Ok(Some(Stop::AlreadyStopping))) => self.state.note("still stopping"),
            Some(Ok(Some(Stop::Ended))) => self.state.note("that turn ended before this stop"),
            // A broken connection says nothing about the turn: show it.
            Some(Err(error)) => self.state.fail(&error),
            Some(Ok(None)) | None => self.state.cancel_refused(),
        }
        // The explicit stop cancels execution; closing a view alone does not.
        self.state.answered();
    }
    /// Note that a message about the log's content was applied: tests read
    /// it to tell a reader that took something from one that did not.
    fn took(&mut self) {
        #[cfg(test)]
        {
            self.taken += 1;
        }
    }
    /// Apply what the turn reported. True if anything changed.
    /// Without a terminal, which is lent, questions wait for it.
    fn drain(&mut self, mut term: Option<&mut Terminal>) -> Result<bool> {
        let mut changed = false;
        if let Some(term) = term.as_deref_mut() {
            for question in std::mem::take(&mut self.asked) {
                self.ask(question, term)?;
                changed = true;
            }
        }
        // An edit or a gap replaces the conversation. Read whole once the
        // lines this batch carried are applied, so a note they hold is not
        // lost to the replay.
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
                Message::Resync => {
                    self.took();
                    self.state.update(turn::Event::Reset);
                    reload = true;
                }
                Message::Event(line) => {
                    // What this view already showed is not shown twice: a
                    // record it replayed itself, a line another read applied,
                    // or a live file read again from its start.
                    let seen = self.worker.as_ref().map_or(0, Worker::seen);
                    let record = matches!(line.event, turn::Event::Record(_));
                    if !line.after(seen) {
                        continue;
                    }
                    self.took();
                    let end = line.log_end;
                    let event = line.event;
                    // Another view's settings are news only while this view
                    // has none of its own waiting: its own goes over the log
                    // as it records it. While a turn of this view runs, the
                    // log's ones are older than what it records as it ends.
                    if let turn::Event::Record(Record::Settings(settings)) = &event {
                        let settings = settings.clone();
                        if self.working() {
                            self.settled = Some(settings);
                        } else if self.settled.as_ref() == Some(&self.settings()) {
                            self.take_settings(settings);
                        } else {
                            self.settled = Some(settings);
                        }
                    }
                    if let turn::Event::Record(Record::Frame(frame)) = &event
                        && !self.reframe.pending()
                    {
                        self.take_frame(frame);
                    }
                    // An edit another view made replaces the conversation:
                    // read the log whole, and replace the rows instead of
                    // adding to them. An edit of this view's own turn — a
                    // compaction — keeps the rows it shows.
                    if matches!(event, turn::Event::Record(Record::Edit { .. })) {
                        if !self.working() {
                            reload = true;
                        }
                    } else {
                        self.state.followed(event);
                    }
                    if record && let Some(worker) = &self.worker {
                        worker.rendered(end);
                    }
                }
                Message::Approval(question) => match term.as_deref_mut() {
                    Some(term) => self.ask(question, term)?,
                    None => self.asked.push(question),
                },
                Message::Resolved(run, id) => {
                    self.asked
                        .retain(|question| (question.run, question.id) != (run, id));
                    self.state.resolved(run, id, self.clock.now());
                }
                Message::Returned(returned) => {
                    let through = returned.iter().map(|entry| entry.sequence).max();
                    self.state
                        .returned(returned.into_iter().map(|entry| entry.text).collect());
                    if let (Some(worker), Some(through)) = (&self.worker, through)
                        && let Err(error) = worker.acknowledge(through)
                    {
                        self.state.fail(&error);
                    }
                }
                Message::Observed(run, through) => {
                    // Bookkeeping only: what runs is drawn from the records
                    // and from this view's own start.
                    if let Some(worker) = &mut self.worker {
                        worker.observe(run, through);
                    }
                    continue;
                }
                Message::Pending(receipts, through) => {
                    if let Some(worker) = &mut self.worker {
                        self.state.pending(worker.pending(&receipts, through));
                    }
                }
                Message::Finished(failure) => {
                    self.took();
                    self.asked.retain(|question| question.run != failure.run);
                    // The authority finished this run: a poll that predates
                    // our own admission must not leave it as the target.
                    if let Some(worker) = &mut self.worker {
                        worker.finished(failure.run);
                    }
                    let live = self.worker.as_ref().and_then(Worker::live);
                    if live.is_none_or(|live| live == failure.run) {
                        // The log holds no `Done` for this run: its own
                        // record, memory only, ends the turn on screen.
                        if !failure.recorded
                            && let Some(done) = failure.done.clone()
                        {
                            self.state.update(turn::Event::Record(done));
                        }
                        self.state.finished(&failure.result());
                    }
                    self.settle();
                    // A turn that ends here is one the reader has seen.
                    if self.path.exists() {
                        session::list::checked(&self.path);
                    }
                }
                Message::Spending(total, agents) => {
                    // The same counts and children are no news: a view that
                    // is told them again has nothing to redraw.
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
            self.state.since = Some(self.clock.moment());
        }
        Ok(changed)
    }
    /// Put the run's question to the user, unless a stop came first; keys
    /// typed before it flooded in are not its answer.
    fn ask(&mut self, question: lh_core::authority::Question, term: &mut Terminal) -> Result<()> {
        let Some(active) = self.worker.as_ref() else {
            return Ok(());
        };
        if active.stopped() {
            return Ok(());
        }
        if !self.state.asking() && active.discard_input(&mut term.keys)? {
            self.state.message = "input flood before approval".into();
        }
        if active.stopped() {
            self.state.model_stopped();
            self.state.activity = Some("cancelling");
            return Ok(());
        }
        self.state.ask_display(question, self.clock.now());
        Ok(())
    }
    /// Run a `/` command, `confirmed` once its cost was asked about. True to
    /// exit. Failures show in the status line.
    fn run(&mut self, command: Command, confirmed: bool, term: &mut Terminal) -> bool {
        if command.name == "q" {
            return true;
        }
        // `/environment` is the one command that needs the terminal an
        // editor takes over, so it is answered here.
        let result = match command.name {
            "environment" => self.edit_environment(term),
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
            // Mutations of the selected history still need its writer free.
            _ if self.working() => return Err(Error::new("Busy")),
            ("remove", _) => self.remove(confirmed)?,
            ("compact", text) => {
                // Like every command, not echoed: the turn shows its note.
                self.state.begin();
                self.start(Task::Compact(text))?;
            }
            (name, _) => unreachable!("{name} has no handler"),
        }
        Ok(())
    }
    /// What `/name text` picks: the choice whose value it is, else the one
    /// choice it matches. `run` acts on it; else it goes into the prompt.
    /// Several, or none to fill in, open the list. Typed text that matches
    /// none is acted on as it is: a hidden profile, an id in any case.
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
    /// Act on `/name value`, `confirmed` once its cost was asked about.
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
    /// The choices for `/name`'s argument, the current one marked.
    fn choices(&mut self, name: &str) -> Result<Vec<Item>> {
        match name {
            "profile" => Ok(self.profiles()),
            "effort" => Ok(self.efforts()),
            "session" => self.sessions(),
            _ => self.prompts(),
        }
    }
    /// The profiles, each with its model and what switching to it does to
    /// this session: keeps the provider's cache, or re-reads the
    /// conversation. Hidden ones are left out, the current one aside.
    fn profiles(&mut self) -> Vec<Item> {
        // Hand-added profiles appear without a restart.
        if let Ok(names) = Config::shown(self.config_path, &self.cfg.name) {
            self.cfg.profiles = names;
        }
        let history = session::history(&self.path, &cancel::CANCELLED);
        // Before the first turn there is nothing to keep.
        let history = history.ok().filter(|history| history.turns > 0);
        let profiles = self.cfg.profiles.clone();
        (profiles.into_iter())
            .map(|name| {
                let detail = match (self.next(&name), &history) {
                    (Err(error), _) => error.name().to_owned(),
                    (Ok((next, _)), Some(history)) => {
                        let note = turn::note(&next, history, &self.path);
                        let note = note.unwrap_or("keeps cache".into());
                        format!("{} · {note}", next.profile.model)
                    }
                    (Ok((next, _)), None) => next.profile.model.clone(),
                };
                Item {
                    current: name == self.cfg.name,
                    label: name.clone(),
                    value: name,
                    detail,
                    ..Item::default()
                }
            })
            .collect()
    }
    fn efforts(&self) -> Vec<Item> {
        let current = self.cfg.reasoning_effort().unwrap_or(Effort::Default);
        (self.cfg.efforts().iter())
            .map(|effort| Item {
                value: effort.label().into(),
                label: effort.label().into(),
                detail: String::new(),
                current: *effort == current,
                ..Item::default()
            })
            .collect()
    }
    /// The wire the next request goes to: the newest frame's, unless a whole
    /// frame of the config is still to be recorded, or there is none yet.
    fn sending_wire(&self) -> Wire {
        if self.reframe.whole {
            return self.cfg.profile.wire;
        }
        let history = session::history(&self.path, &cancel::CANCELLED).ok();
        let frame = history.and_then(|history| history.frame);
        frame.map_or(self.cfg.profile.wire, |frame| frame.wire)
    }
    fn set_effort(&mut self, value: &str) -> Result<()> {
        let effort = Effort::parse(value)
            .ok_or_else(|| lh_config::settings::invalid_effort(self.cfg.efforts()))?;
        // The wire that sends the effort must take it, whatever the config
        // now says.
        let wire = self.sending_wire();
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
            .note(&noted(format!("effort {}", effort.label()), cache));
        Ok(())
    }
    /// Name the session. It is a setting, so a rename changes no
    /// conversation. Before the session exists it waits for the first turn.
    fn set_name(&mut self, name: Option<&str>) -> Result<()> {
        if let Some(name) = name
            && !lh_core::text::valid_label(name)
        {
            return Err(Error::new("InvalidName"));
        }
        self.name = name.map(str::to_owned);
        self.state.meta.name = self.name.clone();
        self.settle();
        let note = match name {
            Some(name) => format!("name {name}"),
            None => "name cleared".into(),
        };
        self.state.note(&note);
        Ok(())
    }
    /// The settings as they are now.
    fn settings(&self) -> Settings {
        Settings {
            name: self.name.clone(),
            profile: self.cfg.name.clone(),
            effort: self.cfg.effort,
            environment: self.launcher.clone(),
        }
    }
    /// Record the settings the user changed here, if any, and the frame
    /// when the user changed what the model sees; another view's changes in
    /// the log stay. A running turn records them as it ends, and a session
    /// not created yet with its first turn. A log that cannot take them does
    /// not stop the command; the status line says why.
    fn settle(&mut self) {
        let settings = self.settings();
        if !settings.differs(self.settled.as_ref()) && !self.reframe.pending() {
            return;
        }
        if self.working() {
            // A running owner persists field-wise name/effort edits only
            // after its accepted work and queued follow-ups release the log.
            if self.reframe.whole || self.reframe.instructions.is_some() {
                return;
            }
            let result = self
                .worker
                .as_ref()
                .ok_or(Error::new("RuntimeUnavailable"))
                .and_then(|worker| {
                    worker.settle(self.settled.as_ref(), &settings, self.reframe.effort)
                });
            match result {
                Ok(()) => {
                    self.settled = Some(settings);
                    self.reframe = Reframe::default();
                }
                Err(error) => self.state.fail(&error),
            }
            return;
        }
        if !self.path.exists() {
            return;
        }
        let (cfg, reframe) = (&self.cfg, &self.reframe);
        let build = |history: &History| reframe.frame(cfg, history);
        let frame: Option<session::Framer<'_>> = reframe.pending().then_some(&build);
        let (base, flag) = (self.settled.as_ref(), &cancel::CANCELLED);
        match session::settle(&self.path, base, &settings, frame, flag) {
            Ok(written) => {
                (self.settled, self.reframe) = (Some(settings), Reframe::default());
                self.wrote(written);
            }
            Err(error) => self.state.fail(&error),
        }
    }
    /// What applying `cfg` to this session does, in words; `None` when it
    /// changes nothing, or there is no session yet.
    fn cache(&self, cfg: &Config) -> Option<String> {
        let history = session::history(&self.path, &cancel::CANCELLED).ok()?;
        turn::note(cfg, &history, &self.path)
    }
    /// What recording `reframe` does to this session, in words, priced at
    /// this profile's rates; `None` when it changes nothing.
    fn change(&self, reframe: &Reframe) -> Option<String> {
        let history = session::history(&self.path, &cancel::CANCELLED).ok()?;
        let frame = reframe.frame(&self.cfg, &history);
        turn::change(
            &history,
            &frame,
            lh_engine::settings::rates(&self.cfg.profile, &frame.model),
            &self.path,
            &self.cfg.profile.media,
        )
    }
    /// A turn another view started, whose writer died: no `Done` comes, so
    /// the log's own lock says it ended. True if that changed anything.
    /// The runtime went away: what it ran is its own, and the turn on
    /// screen ends here. The draft and the returned input stay; a new
    /// runtime follows.
    fn lost(&mut self, error: &Error) {
        let seen = self.worker.take().map_or(0, |worker| worker.seen());
        self.state
            .note(&format!("the runtime went away ({})", error.name()));
        self.state.activity = None;
        self.state.since = None;
        self.state.message = "runtime lost \u{b7} reconnecting".into();
        self.detached = Some((seen, Clock::default().now()));
    }
    /// Attach to a new runtime once a lost one is due another try: now,
    /// then once a second while none answers. True once attached.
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
    /// How long the loop sleeps when no key, worker or resize wakes it:
    /// until the spinner's next step while a turn shows its time, a little
    /// while another process's turn is followed or a lost runtime is due
    /// another try, and otherwise until something happens.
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
        if self.state.following && !session::locked(&self.path) {
            self.state.unfollowed();
            return true;
        }
        false
    }
    /// This view wrote `range` of the log itself, with nothing unread before
    /// it: what it showed now ends there, and a prompt is checked against it.
    fn wrote(&mut self, range: std::ops::Range<u64>) {
        let Some(worker) = &self.worker else {
            return;
        };
        if worker.seen() == range.start && range.end > range.start {
            worker.rendered(Some(range.end));
        }
        // The runtime did not make this change: every view of the session
        // is told.
        worker.wake();
    }
    /// Read the log whole again: it no longer goes on from what was read, or
    /// it began elsewhere. One that cannot be read is noted once, and the
    /// length read so far kept, so a prompt is still checked against it.
    fn reload(&mut self) -> bool {
        match session::follow_all(&self.path, &cancel::CANCELLED) {
            Ok((history, follow)) => {
                let changed = follow.bytes() > 0;
                self.state.replay(&history);
                if changed {
                    self.state.note("the log changed; shown again");
                }
                self.lost = false;
                // A running turn defers this view's settings to its end, so a
                // whole read finds the log's older ones: they are not news,
                // and taking them would undo a change already accepted.
                if !(self.working() && self.settled.is_some())
                    && let Some(settings) = history.settings
                {
                    self.take_settings(settings);
                }
                if let Some(frame) = &history.frame {
                    self.take_frame(frame);
                }
                if let Some(worker) = &self.worker {
                    worker.rendered(Some(follow.bytes()));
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
    /// Take the settings another view of the session recorded: its name,
    /// profile, and effort. One this view cannot take is noted,
    /// and its own kept, but not recorded: the user did not change it.
    fn take_settings(&mut self, settings: Settings) {
        if !settings.differs(self.settled.as_ref()) {
            return;
        }
        self.launcher.clone_from(&settings.environment);
        if settings.name != self.name {
            self.name = settings.name.clone();
            match &self.name {
                Some(name) => self.state.note(&format!("name {name}")),
                None => self.state.note("name cleared"),
            }
        }
        if settings.profile != self.cfg.name || settings.effort != self.cfg.effort {
            let next = Config::load(self.config_path, Some(&settings.profile))
                .and_then(|cfg| turn::continued(cfg, settings.effort));
            match next {
                Ok(next) => {
                    if next.name != self.cfg.name {
                        self.state.note(&format!("profile {}", next.name));
                    }
                    if next.effort != self.cfg.effort {
                        let effort = next.effort.unwrap_or(Effort::Default);
                        self.state.note(&format!("effort {}", effort.label()));
                    }
                    self.use_config(next);
                }
                Err(error) => {
                    let (profile, name) = (&settings.profile, error.name());
                    self.state
                        .note(&format!("profile {profile} not followed: {name}"));
                }
            }
        }
        self.settled = Some(self.settings());
        (self.state.meta, self.state.host) = self.meta();
    }
    /// Take the instructions of a frame another view of the session
    /// recorded: ones it edited with ctrl-g are this session's here too, so a
    /// turn here does not call them a config change.
    fn take_frame(&mut self, frame: &Frame) {
        let own = Config::load(self.config_path, Some(&self.cfg.name));
        let own = own.map(|cfg| cfg.prompts.instructions.clone());
        self.instructions = match own {
            Ok(own) if own == frame.instructions => None,
            _ => Some(frame.instructions.clone()),
        };
        (self.cfg.prompts.instructions).clone_from(&frame.instructions);
    }
    /// Drop the last `count` prompts and what followed them: an edit, like
    /// one made with ctrl-g. The first of them returns to the prompt.
    fn rewind(&mut self, count: usize) -> Result<()> {
        let nothing = || Error::new("NothingToRewind");
        let (history, read) = match session::follow(&self.path, &cancel::CANCELLED) {
            Err(error) if error.name() == Error::FILE_NOT_FOUND => return Err(nothing()),
            read => read?,
        };
        // The prompts dropped are ones the user saw.
        if self.worker.as_ref().map(Worker::seen) != Some(read.bytes()) {
            return Err(Error::new("SessionChanged"));
        }
        let messages = &history.messages;
        let (index, prompt) = (messages.iter().enumerate())
            .filter(|(_, m)| m.typed())
            .nth_back(count.checked_sub(1).ok_or_else(nothing)?)
            .ok_or_else(nothing)?;
        let prompt = prompt.content.clone().unwrap_or_default();
        let entries = (0..index).map(Entry::Keep).collect();
        let (_, written) = session::edit(&self.path, messages, entries, &cancel::CANCELLED)?;
        // The rows of the dropped prompts leave the screen: the log is read
        // again whole and the view replaces what it showed.
        let (history, follow) = session::follow_all(&self.path, &cancel::CANCELLED)?;
        self.state.replay(&history);
        if let Some(worker) = &self.worker {
            worker.rendered(Some(follow.bytes().max(written.end)));
        }
        self.state.rewound(count, prompt);
        Ok(())
    }
    /// The prompts `/rewind` can drop, newest first: N drops the last N.
    fn prompts(&self) -> Result<Vec<Item>> {
        let history = match session::history(&self.path, &cancel::CANCELLED) {
            Err(error) if error.name() == Error::FILE_NOT_FOUND => None,
            read => Some(read?),
        };
        let typed = history
            .iter()
            .flat_map(|h| h.messages.iter())
            .filter(|m| m.typed());
        let mut items: Vec<Item> = typed
            .map(|message| {
                let text = message.content.as_deref().unwrap_or("");
                let first = text.lines().next().unwrap_or("");
                let more = if text.contains('\n') { " …" } else { "" };
                Item {
                    label: format!("{first}{more}"),
                    ..Item::default()
                }
            })
            .collect();
        items.reverse();
        for (index, item) in items.iter_mut().enumerate() {
            item.value = (index + 1).to_string();
            item.detail = format!("drops {}", plural(index + 1, "prompt"));
        }
        if items.is_empty() {
            return Err(Error::new("NothingToRewind"));
        }
        Ok(items)
    }
    /// The configuration `/profile name` makes: the profile read anew, in
    /// this directory, at this effort where it offers it; and the effort it
    /// drops, if any.
    fn next(&self, name: &str) -> Result<(Config, Option<Effort>)> {
        let mut next = Config::load(self.config_path, Some(name))?;
        let effort = self.cfg.effort;
        let dropped = effort.filter(|effort| !next.efforts().contains(effort));
        if let (Some(effort), None) = (effort, dropped) {
            next.set_effort(effort)?;
        }
        Ok((next, dropped))
    }
    /// Re-read the configuration and adopt a profile, the current one too:
    /// its whole frame is recorded, so where requests go and what the model
    /// sees follow it, and the session runs through that profile's launcher.
    /// A switch that costs something asks first, unless `confirmed`.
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
                .note(&format!("effort {label} not offered by {}", next.name));
        }
        self.state
            .note(&noted(format!("profile {}", next.name), cache));
        if (self.instructions.as_ref()).is_some_and(|edited| *edited != next.prompts.instructions) {
            self.state
                .note("the instructions edited with ctrl-g give way to the config's");
        }
        let whole = Reframe {
            whole: true,
            ..Reframe::default()
        };
        self.state.keys = next.ui.keys.clone();
        // The switch is the user's, so it moves the session to the new
        // profile's place, replacing an `/environment` override.
        self.launcher = Some(next.profile.environment.clone());
        (self.cfg, self.reframe, self.instructions) = (next, whole, None);
        self.settle();
        Ok(())
    }
    /// Use the session at `path` with `cfg`, named `name` if given. A
    /// recorded session supplies its own launcher; a missing one starts with
    /// the profile's. Nothing changes on failure.
    fn open(&mut self, cfg: Config, path: PathBuf, name: Option<String>) -> Result<()> {
        let opened = self.prepare(cfg, path, name)?;
        let worker = Worker::connect(
            &opened.cfg,
            &opened.path,
            self.sessions,
            Some(opened.seen),
            opened.name.as_deref(),
            self.clock.clone(),
            self.wake.clone(),
        )?;
        self.detached = None;
        self.worker = Some(worker);
        self.adopt(opened);
        self.settle();
        Ok(())
    }
    /// The checks and reads of `open`; nothing is written.
    fn prepare(&self, cfg: Config, path: PathBuf, name: Option<String>) -> Result<Opened> {
        let existing = match std::fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        let (history, seen) = if existing {
            let (history, follow) = session::follow_all(&path, &cancel::CANCELLED)?;
            history.header().ok_or(Error::new("InvalidSession"))?;
            (history, follow.bytes())
        } else {
            (lh_core::history::History::default(), 0)
        };
        Ok(Opened {
            cfg,
            path,
            existing,
            history,
            seen,
            name,
        })
    }
    fn adopt(&mut self, opened: Opened) {
        let Opened {
            mut cfg,
            path,
            existing,
            history,
            seen,
            name,
        } = opened;
        // The status line and every turn keep this process's `--auto`; a
        // session opened later was read from a file that has no such field.
        cfg.auto = self.cfg.auto;
        let recorded = history.settings.as_ref();
        let profile = cfg.name.clone();
        self.name = name.or_else(|| recorded?.name.clone());
        self.launcher = recorded.and_then(|recorded| recorded.environment.clone());
        // Opening changes neither the profile nor the frame, even where the
        // config no longer has the profile the session used last.
        self.settled = recorded.map(|recorded| Settings {
            profile: cfg.name.clone(),
            effort: cfg.effort,
            ..recorded.clone()
        });
        (self.reframe, self.instructions) = (Reframe::default(), None);
        self.state.select();
        (self.cfg, self.path) = (cfg, path);
        let cfg = self.cfg.clone();
        Self::bound(&mut self.state, &cfg);
        (self.state.meta, self.state.host) = self.meta();
        self.state.replay(&history);
        if let Some(gone) = recorded.filter(|recorded| recorded.profile != profile) {
            let profile = &gone.profile;
            self.state.note(&format!(
                "profile {profile} is not in the config: the session keeps its frame \
                 until `/profile NAME` applies one"
            ));
        }
        self.state.children = lh_core::usage::UsageTotal {
            unpriced: !history.children.is_empty(),
            ..lh_core::usage::UsageTotal::default()
        };
        // What the replay showed is read: the reader goes on from here, and
        // nothing this view has shown counts as unseen.
        if let Some(worker) = &self.worker {
            worker.rendered(Some(seen));
        }
        if existing {
            session::list::checked(&self.path);
        }
        // The first open already printed this on stdout as the startup
        // line; a later one is a note, since the UI owns the screen by then.
        if std::mem::replace(&mut self.opened, true) {
            let new = if existing { "" } else { "new " };
            (self.state).note(&format!(
                "{new}session {}",
                session::id::id(self.sessions, &self.path)
            ));
        }
    }
    /// This session's id, as the startup line and the notes show it.
    /// Start a session here, optionally named, with this profile read anew.
    /// Nothing is written yet, so the name waits for the first turn, like
    /// `/name` before one.
    fn new_session(&mut self, name: Option<String>) -> Result<()> {
        if name
            .as_deref()
            .is_some_and(|name| !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidName"));
        }
        let (cfg, _) = self.next(&self.cfg.name)?;
        self.open(cfg, session::fresh(self.sessions)?, name)
    }
    /// `/remove`: hide this session, and its child sessions, then start a new
    /// one, asking first. Its files stay, so nothing a model wrote is lost;
    /// a session with no log has nothing to hide, and one outside the sessions
    /// root is the user's own directory, which lh leaves alone.
    fn remove(&mut self, confirmed: bool) -> Result<()> {
        if session::locked(&self.path) {
            return Err(Error::new("Busy"));
        }
        if !self.path.exists() {
            self.state
                .note("nothing to remove: this session has no log");
            return Ok(());
        }
        if !session::id::under_root(self.sessions, &self.path) {
            self.state
                .note("not removed: this session is outside the sessions root");
            return Ok(());
        }
        let path = self.path.clone();
        let id = session::id::id(self.sessions, &path);
        if !confirmed {
            let question = match session::children(&path).len() {
                0 => format!("remove session {id} from the list: its files stay"),
                n => format!(
                    "remove session {id} and {} from the list: their files stay",
                    plural(n, "child session")
                ),
            };
            let command = Command {
                name: "remove",
                arg: None,
            };
            self.state.local.confirm(question, command);
            return Ok(());
        }
        // The next session stands up first: the view is never between
        // sessions. Nothing is deleted: the session and its children are
        // marked removed, so the picker leaves them out and their files stay.
        self.new_session(None)?;
        session::removed_by(&path)?;
        self.state
            .note(&format!("removed session {id}: its files stay"));
        Ok(())
    }
    /// The newest sessions: each its name, else its id, then its id, the day
    /// it began, where, and its profile.
    fn sessions(&self) -> Result<Vec<Item>> {
        let inventory =
            lh_host::file::missing(session::list::inventory(self.sessions, SESSION_LIMIT))?
                .ok_or(Error::new("NoSessions"))?;
        if inventory.entries.is_empty() {
            return Err(Error::new("NoSessions"));
        }
        let mut items: Vec<Item> = (inventory.entries.iter())
            .map(|entry| {
                let settings = entry.settings.as_ref();
                let name = settings.and_then(|s| s.name.clone());
                let profile = settings.map_or("-", |s| s.profile.as_str());
                let date = line::date(entry.created_ms);
                let mut detail = vec![date, profile.to_owned()];
                if name.is_some() {
                    detail.insert(0, entry.id.clone());
                }
                // A session another view runs says so first, before its id,
                // and one that finished unseen says it ended.
                if entry.busy {
                    detail.insert(0, "running".into());
                } else if entry.done {
                    detail.insert(0, "done".into());
                }
                Item {
                    value: entry.id.clone(),
                    label: name.unwrap_or_else(|| entry.id.clone()),
                    detail: detail.join(" · "),
                    current: entry.path == self.path,
                    running: entry.busy,
                    done: entry.done,
                }
            })
            .collect();
        // The sessions that want a reader first: the ones that run, then the
        // ones that finished unseen; the rest keep the newest first.
        items.sort_by_key(|item| (!item.running, !item.done));
        Ok(items)
    }
    /// The session after this one, or before it, among those that run or
    /// finished unseen: Ctrl-Left and Ctrl-Right walk them, and the list
    /// wraps. A view of no such session starts at the first, or the last.
    fn step(&mut self, back: bool) -> Result<()> {
        let items = self.sessions()?;
        let open: Vec<usize> = (items.iter().enumerate())
            .filter(|(_, item)| item.running || item.done)
            .map(|(at, _)| at)
            .collect();
        if open.is_empty() {
            self.state
                .note("no other session runs or waits: nothing to step to");
            return Ok(());
        }
        let here = items.iter().position(|item| item.current);
        let Some(target) = stepped(&open, here, back) else {
            self.state
                .note("that is the only session that runs or waits");
            return Ok(());
        };
        self.resume(&items[target].value)
    }
    /// Open the session with id `arg`, as typed in any case.
    fn resume(&mut self, arg: &str) -> Result<()> {
        let path = session::id::locate(self.sessions, arg)?;
        let cfg = turn::resume(self.config_path, &path, None, false)?;
        let cfg = cfg.ok_or_else(|| Error::new(Error::UNKNOWN_SESSION).path(&path))?;
        self.open(cfg, path, None)
    }
    /// Edit the conversation and the prompt in `$VISUAL` or `$EDITOR`.
    /// During a turn, only the prompt: the conversation is the turn's.
    /// Failures show in the status line.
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
    /// A release ends the selection a drag made: what it covered is on the
    /// terminal's clipboard, and the frame draws none of it reversed.
    fn copy(&mut self, term: &Terminal) {
        let Some(selection) = self.state.local.released() else {
            return;
        };
        let Some(text) = term.selected(&selection) else {
            return;
        };
        if let Err(error) = term.copy(&text, self.state.host.tmux) {
            self.state.fail(&error);
        }
    }
    /// Show the file a call wrote in the reader's pager: the output never
    /// joins the transcript, so the row that names it is the way to it.
    fn view(&mut self, name: &str, term: &mut Terminal) {
        let path = match file::Directory::open(&self.path) {
            Ok(dir) => dir.path().join(name),
            Err(error) => return self.state.fail(&error),
        };
        if !path.is_file() {
            return self.state.note("that call wrote no output");
        }
        let pager = program(&["PAGER"], "less");
        if let Err(error) = self.lend(term, &pager, &path, "PagerFailed") {
            self.state.fail(&error);
        }
    }
    /// Show `text` in the reader's pager, through a private file: the whole
    /// call a question waits on, when the strip could not hold it.
    fn page(&mut self, text: &str, term: &mut Terminal) {
        let pager = program(&["PAGER"], "less");
        let shown =
            Temp::new(text).and_then(|file| self.lend(term, &pager, &file.0, "PagerFailed"));
        if let Err(error) = shown {
            self.state.fail(&error);
        }
    }
    /// Reopens the text with the problem on top until it reads back. Text
    /// without blocks, or unchanged since the problem, is discarded.
    fn edit_conversation(&mut self, term: &mut Terminal) -> Result<()> {
        // A session with no log yet holds the system message and nothing
        // else: the rules this turn would send stand in for it, so a chat can
        // be framed before its first prompt.
        let mut history = match session::history(&self.path, &cancel::CANCELLED) {
            Ok(history) => history,
            Err(error) if error.name() == Error::FILE_NOT_FOUND => History::default(),
            Err(error) => return Err(error),
        };
        let fresh = history.messages.is_empty();
        if fresh {
            let system = lh_core::conversation::Message::text(
                lh_core::conversation::Role::System,
                self.cfg.prompts.instructions.clone(),
            );
            history.messages.push(system);
        }
        let messages = &history.messages;
        let mut text = edit::render(messages, &self.state.prompt.text);
        let mut previous = None;
        loop {
            let back = self.edit_text(term, &text, edit::LIMIT)?;
            let body = edit::body(&back).map(str::to_owned);
            let Some(body) = body.filter(|body| previous.as_ref() != Some(body)) else {
                self.state.note("edit discarded");
                return Ok(());
            };
            let (cwd, kinds) = (&self.state.host.cwd, &self.cfg.profile.media);
            let mut add = |path: &str| attach(path, cwd, kinds, &self.path);
            let parsed = edit::parse(&back, messages, &mut add);
            let applied = parsed.and_then(|edit| match edit.entries.clone() {
                // Nothing to change yet: a new chat takes its system message,
                // and its first prompt writes the rest.
                Some(_) if fresh => Err(
                    "a chat with no messages cannot take one: write its system block, then send the first prompt"
                        .to_owned(),
                ),
                None => Ok((edit, None)),
                Some(entries) => session::edit(&self.path, messages, entries, &cancel::CANCELLED)
                    .map(|edited| (edit, Some(edited)))
                    .map_err(|error| error.name().to_owned()),
            });
            match applied {
                Ok((edit, edited)) => {
                    if let Some((_, written)) = &edited {
                        self.wrote(written.clone());
                        self.state.usage.last = None;
                        // The editor replaced the conversation: show what it
                        // kept, not the rows it removed.
                        if let Ok((history, follow)) =
                            session::follow_all(&self.path, &cancel::CANCELLED)
                        {
                            self.state.replay(&history);
                            if let Some(worker) = &self.worker {
                                worker.rendered(Some(follow.bytes().max(written.end)));
                            }
                        }
                    }
                    // New instructions are a new frame.
                    let mut cache = None;
                    if let Some(instructions) = edit.instructions.clone() {
                        let change = Reframe {
                            instructions: Some(instructions.clone()),
                            ..Reframe::default()
                        };
                        cache = self.change(&change);
                        self.cfg.prompts.instructions.clone_from(&instructions);
                        self.instructions = Some(instructions.clone());
                        self.reframe.instructions = Some(instructions);
                        self.settle();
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
                        self.state.note(&noted(note, cache));
                        // What the edit costs the replies after it.
                        let unsent =
                            session::history(&self.path, &cancel::CANCELLED).and_then(|h| {
                                let media = &self.cfg.profile.media;
                                (h.frame.as_ref()).map_or(Ok(0), |f| {
                                    turn::dropped(f, &h.messages, &self.path, media)
                                })
                            });
                        if let Ok(count) = unsent {
                            self.state.unsent(count);
                        }
                    }
                    self.state.edited(edit.prompt);
                    // Keys typed while the editor had the terminal belong to
                    // it, not to the screen it came back to.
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
    /// Hand the terminal to `program FILE`. A running turn goes on: its
    /// events are taken as they come, until one needs the terminal.
    fn lend(
        &mut self,
        term: &mut Terminal,
        program: &str,
        path: &Path,
        failed: &'static str,
    ) -> Result<()> {
        // Folding goes on while the program has the screen; only painting
        // waits for it to give the screen back.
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
        // The program had the screen: read the log again, so the next draw
        // writes the transcript back from the top instead of leaving the
        // program's own rows there.
        self.relaid()?;
        result
    }
    /// Edit `text` through a private file.
    fn edit_text(&mut self, term: &mut Terminal, text: &str, limit: usize) -> Result<String> {
        let file = Temp::new(text)?;
        let editor = program(&["VISUAL", "EDITOR"], "vi");
        self.lend(term, &editor, &file.0, "EditorFailed")?;
        lh_host::file::read(&file.0, limit)
    }
    /// `/environment`: edit the launcher this session's commands run through
    /// in `$EDITOR`, one word per line, the program first. Text that reads
    /// back unchanged, or not at all, changes nothing and says why, and the
    /// note names the launcher in effect, which is what the editor showed.
    fn edit_environment(&mut self, term: &mut Terminal) -> Result<()> {
        let current = self.launcher_in_effect();
        if current.program.to_str().is_none() {
            let note = "environment unchanged: its program is not text";
            self.state.note(note);
            return Ok(());
        }
        let text = edit::launcher(&current);
        // The launcher in effect must fit the one grammar an editor shows, or
        // an edit would split a word and run something else.
        match edit::argv(&text) {
            Ok(read) if read == current => {}
            Ok(_) => {
                self.state
                    .note("environment unchanged: a word holds a line break");
                return Ok(());
            }
            Err(error) => {
                let name = error.name();
                self.state.note(&format!("environment unchanged: {name}"));
                return Ok(());
            }
        }
        let back = self.edit_text(term, &text, edit::LIMIT)?;
        if back == text {
            self.state.note("environment unchanged");
            return Ok(());
        }
        let next = match edit::argv(&back) {
            Ok(next) => next,
            Err(error) => {
                let name = error.name();
                self.state.note(&format!("environment unchanged: {name}"));
                return Ok(());
            }
        };
        self.launcher = Some(next.clone());
        if session::list::recorded(&self.path).is_err() {
            // No header yet, so no record to append to: the runtime holds the
            // launcher until the header the first turn writes takes it.
            self.cfg.profile.environment.clone_from(&next);
            let mut base = self.settings();
            base.environment = None;
            let settled = self.settings();
            let result = self
                .worker
                .as_ref()
                .ok_or(Error::new("RuntimeUnavailable"))
                .and_then(|worker| worker.settle(Some(&base), &settled, self.reframe.effort));
            match result {
                Ok(()) => self.settled = Some(settled),
                Err(error) => self.state.fail(&error),
            }
        }
        self.settle();
        self.state
            .note(&format!("environment {}", launcher_line(&next)));
        Ok(())
    }
    /// The launcher this session's commands run through: the one recorded
    /// here or by another view, else the header's, else the profile's.
    fn launcher_in_effect(&self) -> Argv {
        if let Some(launcher) = &self.launcher {
            return launcher.clone();
        }
        let header = session::list::recorded(&self.path).map(|(header, _)| header.environment);
        header.unwrap_or_else(|_| self.cfg.profile.environment.clone())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stepping_takes_the_next_or_the_previous_open_session_and_wraps() {
        // Rows 1 and 3 of the list run or finished unseen.
        let open = [1, 3];
        assert_eq!(super::stepped(&open, Some(1), false), Some(3));
        assert_eq!(super::stepped(&open, Some(1), true), Some(3), "it wraps");
        assert_eq!(super::stepped(&open, Some(3), true), Some(1));
        assert_eq!(super::stepped(&open, Some(3), false), Some(1));
        // The session in view is one of the others: the step starts at the
        // first or the last of them, never at itself.
        assert_eq!(super::stepped(&open, None, false), Some(1));
        assert_eq!(super::stepped(&open, None, true), Some(3));
        assert_eq!(super::stepped(&open, Some(0), false), Some(1));
        // Nothing else runs or waits.
        assert_eq!(super::stepped(&[1], Some(1), false), None);
        assert_eq!(super::stepped(&[1], Some(1), true), None);
        assert_eq!(super::stepped(&[1], None, false), Some(1));
    }

    /// A PNG of 2x1 pixels, as far as lh checks one.
    fn png() -> Vec<u8> {
        let chunk = |kind: &[u8], data: &[u8]| {
            [&(data.len() as u32).to_be_bytes()[..], kind, data, &[0; 4]].concat()
        };
        [
            &b"\x89PNG\r\n\x1a\n"[..],
            &chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, 8, 2, 0, 0, 0]),
            &chunk(b"IDAT", b"x"),
            &chunk(b"IEND", b""),
        ]
        .concat()
    }
    #[test]
    fn an_added_file_is_read_from_the_working_directory_and_stored() {
        use lh_core::media::{KINDS, Kind};
        use std::fs;
        let png = png();
        let tmp = lh_testkit::tempdir();
        let (cwd, session) = (tmp.path().join("work"), tmp.path().join("session"));
        for dir in [&cwd, &session] {
            lh_host::file::create_dir(dir).unwrap();
        }
        fs::write(cwd.join("shot.png"), &png).unwrap();
        let media = super::attach("shot.png", &cwd, &KINDS, &session).unwrap();
        assert_eq!((media.name.as_deref(), media.width), (Some("shot.png"), 2));
        assert_eq!(fs::read(session.join(media.file())).unwrap(), png);
        let cases: [(&str, &[Kind], &str); 3] = [
            ("gone.png", &KINDS, "gone.png: FileNotFound"),
            (
                "shot.png",
                &[],
                "this profile takes no files: its `media` is empty",
            ),
            (
                "shot.png",
                &[Kind::Jpeg],
                "shot.png is PNG; this model takes JPEG: convert it",
            ),
        ];
        for (path, kinds, why) in cases {
            assert_eq!(super::attach(path, &cwd, kinds, &session).unwrap_err(), why);
        }
    }

    // What commands and turns do to the session, without a terminal: keys go
    // through `State` and `act` as they do on screen.
    use super::*;
    use lh_testkit::{Captured, HANG, Peer, call, events, records, response, tempdir, until};
    use serde_json::{Value, json};
    use std::{
        fs,
        sync::{Arc, mpsc},
    };

    /// A reply with `text`, and a call to `command` if given.
    fn reply(text: &str, command: Option<&str>, usage: Value) -> Vec<u8> {
        let mut delta = json!({ "content": text });
        if let Some(command) = command {
            delta["tool_calls"] = json!([call(0, "call-0", command)]);
        }
        let reason = if command.is_some() {
            "tool_calls"
        } else {
            "stop"
        };
        let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
        let usage = json!({"choices":[],"usage":usage});
        response(&(events(&[choice, usage]) + "data: [DONE]\n\n"))
    }
    fn text(text: &str) -> Vec<u8> {
        let usage = json!({"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100});
        reply(text, None, usage)
    }
    fn calls(command: &str) -> Vec<u8> {
        reply(
            "",
            Some(command),
            json!({"prompt_tokens":1,"completion_tokens":1}),
        )
    }
    /// A config with profiles `fixture` (the default) and `other`, both at
    /// `url`, `far` at another endpoint, and the fields in `extra`. Returns
    /// the config and sessions paths.
    fn setup(root: &Path, url: &str, extra: Value) -> (PathBuf, PathBuf) {
        let endpoint = format!("{url}/model");
        let rates = json!({"input_usd_per_million": 2.0, "output_usd_per_million": 10.0});
        let mut file = json!({
            "default": "fixture",
            "profiles": {
                "fixture": {"endpoint": endpoint, "model": "fixture", "reasoning_effort": "high",
                            "reasoning_efforts": ["default", "low", "high"]},
                "other": {"endpoint": endpoint, "model": "other", "cost": rates},
                "far": {"endpoint": format!("{url}/far"), "model": "far"}
            },
            "allow_http": true,
            "policy": {"shell": {"(pwd|true)( [^;&|<>$`()\n]*)?": "allow"}}
        });
        for (field, value) in extra.as_object().unwrap() {
            match field.as_str() {
                // Rules and a launcher are a profile's own, so the fixture's
                // go with it; a place is a profile, so every one takes it.
                "rules" => file["profiles"]["fixture"][field] = value.clone(),
                "environment" => {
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
    #[test]
    fn the_status_line_names_auto() {
        let tmp = lh_testkit::tempdir();
        let (config, sessions) = setup(tmp.path(), "http://127.0.0.1:1", json!({}));
        let cfg = Config::load(&config, None).unwrap();
        let mut ui = Ui::new(cfg, &config, &sessions, lh_host::clock::Clock::test(None)).unwrap();
        ui.cfg.auto = true;
        let (meta, _) = ui.meta();
        assert_eq!(meta.head, "fixture high", "auto is a token of its own");
        assert!(meta.auto);
    }
    #[test]
    fn a_quiet_view_sleeps_until_something_wakes_it() {
        let tmp = lh_testkit::tempdir();
        let (config, sessions) = setup(tmp.path(), "http://127.0.0.1:1", json!({}));
        let cfg = Config::load(&config, None).unwrap();
        let clock = Clock::test(None);
        let mut ui = Ui::new(cfg, &config, &sessions, clock.clone()).unwrap();
        assert_eq!(
            ui.sleep(),
            None,
            "nothing due: only a key or a change wakes it"
        );
        ui.state.since = Some(clock.moment());
        clock.advance(Duration::from_millis(30));
        assert_eq!(
            ui.sleep(),
            Some(lh_front::state::SPIN - Duration::from_millis(30)),
            "a turn's time wakes it at the spinner's next step"
        );
        ui.state.since = None;
        ui.state.following = true;
        assert_eq!(ui.sleep(), Some(FOLLOW));
        ui.state.following = false;
        ui.detached = Some((0, Clock::default().now() + RETRY));
        assert!(ui.sleep().is_some_and(|wait| wait <= RETRY));
    }
    fn body(request: &Captured) -> String {
        String::from_utf8_lossy(&request.body).into_owned()
    }
    fn log(session: &Path) -> Vec<Value> {
        records(&session.join("conversation.jsonl"))
    }
    /// The settings a session's log holds last.
    fn settings(session: &Path) -> Value {
        let mut log = log(session).into_iter();
        log.rfind(|r| r["type"] == "settings").unwrap()
    }
    fn count(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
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
        /// Type `line` and press Enter.
        fn key(&mut self, line: &str) {
            self.state.prompt.set(line.into());
            let action = self.state.key(Key::new(Code::Enter));
            assert!(!self.act(action, &mut terminal::tests::undrawn()).unwrap());
        }
        /// Press one key and act on it.
        fn press(&mut self, code: Code) {
            let action = self.state.key(Key::new(code));
            assert!(!self.act(action, &mut terminal::tests::undrawn()).unwrap());
        }
        /// Say yes to the question waiting, and what that showed.
        fn yes(&mut self) -> String {
            assert!(self.state.question().is_some(), "no question waits");
            self.press(Code::Char('y'));
            self.shown()
        }
        /// `line`, which asks first, then what saying yes showed.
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
            self.pump(|ui| (!ui.working() && ui.state.activity.is_none()).then_some(()));
            self.settled();
            self.shown()
        }
        /// Take what the reader posts about a turn after its end: a turn ends
        /// when its log says so, and what the authority reports about it,
        /// its returned prompts and its warnings, is posted a poll later.
        /// Done once a whole fresh poll brings nothing to apply.
        fn settled(&mut self) {
            assert!(until(|| !self.polled()), "the reader never went quiet");
        }
        /// Take what the reader posted until a whole fresh poll brings nothing
        /// more, as the running UI takes it on each tick. True if it applied
        /// something about the log, or a turn another view ran let go.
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
        /// Take what the reader posts until a poll that began after this call
        /// has posted all it found: what was true when it was called is then
        /// applied. True if anything was. Without a reader, what is waiting.
        fn polled(&mut self) -> bool {
            let Some(worker) = &self.worker else {
                return self.drain(Some(&mut terminal::tests::undrawn())).unwrap();
            };
            let fresh = worker.fresh();
            let mut applied = false;
            let came = until(|| {
                let done = self.worker.as_ref().is_none_or(|w| w.rounds() >= fresh);
                applied |= self.drain(Some(&mut terminal::tests::undrawn())).unwrap();
                done
            });
            assert!(came, "the reader stopped polling");
            applied
        }
        /// The lines printed since last asked, and the status message.
        fn shown(&mut self) -> String {
            let lines = self.state.take().into_iter().map(|line| line.text() + "\n");
            lines.collect::<String>() + &std::mem::take(&mut self.state.message)
        }
        /// What it shows, taken as it comes, until `done` says the rows shown
        /// so far hold what is waited for: a wait on the rows themselves,
        /// bounded by `HANG` as `pump` is.
        fn shown_until(&mut self, mut done: impl FnMut(&str) -> bool) -> String {
            let mut shown = String::new();
            self.pump(|ui| {
                ui.follow();
                shown += &ui.shown();
                done(&shown).then_some(())
            });
            shown
        }
        /// Wait until it has read its log to its end, with no turn in flight:
        /// what another view does next is checked against that, and a view
        /// records its settings as another view's turn ends.
        fn read_to_end(&mut self) {
            let log = self.path.join("conversation.jsonl");
            self.pump(|ui| {
                let end = fs::metadata(&log).map_or(0, |meta| meta.len());
                (!ui.working() && ui.worker.as_ref().map_or(0, Worker::seen) >= end).then_some(())
            });
        }
        /// Take the turn's events until `done` says so.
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
    fn settings_change_in_place_and_a_new_session_records_them_at_its_first_turn() {
        let tmp = tempdir();
        let peer = Peer::start(vec![calls("pwd"), text("a"), text("b"), text("c")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        // Refused changes change nothing, and say why.
        let before = ui.settings();
        for (line, error) in [
            ("/name .hidden", "InvalidName"),
            ("/effort max", "InvalidEffort"),
            ("/cd sub", "UnknownCommand"),
        ] {
            let shown = ui.enter(line);
            assert!(shown.ends_with(error), "{line}: {shown}");
        }
        assert_eq!(ui.settings(), before);
        // Before the first turn they wait, unwritten.
        assert_eq!(ui.enter("/name parser"), "name parser\n");
        assert_eq!(ui.enter("/name .hidden"), "InvalidName");
        assert_eq!(ui.state.meta.name.as_deref(), Some("parser"));
        // The banner names the launcher the profile's commands go through.
        assert_eq!(ui.state.meta.environment, "bash -c");
        assert!(!ui.path.exists());
        ui.enter("run it");
        let path = ui.path.clone();
        let start = log(&path);
        assert!(start[0]["created_ms"].as_u64().unwrap() > 0);
        assert_eq!(start[0]["environment"], json!(["bash", "-c"]));
        // The frame follows the header: what every request carries.
        assert_eq!(start[1]["type"], "frame");
        assert_eq!(
            (&start[1]["model"], &start[1]["effort"]),
            (&json!("fixture"), &json!("high"))
        );
        let expected = json!({"type":"settings","name":"parser","profile":"fixture","effort":null,
            "environment":null});
        assert_eq!(settings(&path), expected);
        // Effort: listed, changed in place with what it costs the cache, and
        // back to the provider's own; each change records a frame.
        assert_eq!(
            ui.list("/effort"),
            ["    default", "    low", "› * high", "3/3"]
        );
        assert_eq!(
            ui.enter("/effort low"),
            "effort low; may re-read ~1000 tokens\n"
        );
        assert_eq!(ui.state.meta.head, "fixture low");
        assert_eq!(settings(&path)["effort"], "low");
        ui.enter("two");
        ui.enter("/effort default");
        ui.enter("three");
        assert_eq!(ui.enter("/name"), "name cleared\n");
        assert_eq!(settings(&path)["name"], Value::Null);
        assert_eq!(count(&sessions), 1);
        let efforts: Vec<_> = (log(&path).iter())
            .filter(|r| r["type"] == "frame")
            .map(|r| r["effort"].clone())
            .collect();
        assert_eq!(efforts, ["high", "low", "default"]);
        let requests = peer.finish();
        let bodies: Vec<Value> = (requests.iter())
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        let efforts: Vec<_> = bodies
            .iter()
            .map(|b| b["reasoning_effort"].as_str())
            .collect();
        assert_eq!(efforts, [Some("high"), Some("high"), Some("low"), None]);
        for body in bodies {
            // The name is a label: it is not sent.
            assert!(!body.to_string().contains("parser"), "{body}");
        }
    }

    #[test]
    fn a_hidden_profile_is_not_listed_and_works_by_name() {
        let tmp = tempdir();
        let (config, sessions) = setup(tmp.path(), "http://127.0.0.1:9", json!({}));
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["profiles"]["other"]["hidden"] = json!(true);
        lh_testkit::write(&config, file);
        let mut ui = Ui::test(&config, &sessions, None, None);
        // Before the first turn a switch keeps or re-reads nothing.
        assert_eq!(
            ui.list("/profile"),
            ["    far      far", "› * fixture  fixture", "2/2"]
        );
        assert!(ui.enter("/profile other").starts_with("profile other"));
        assert_eq!(ui.cfg.name, "other");
        // The current one is listed even while hidden.
        assert_eq!(
            ui.list("/profile"),
            [
                "    far      far",
                "    fixture  fixture",
                "› * other    other",
                "3/3"
            ]
        );
    }

    #[test]
    fn effort_is_checked_against_the_wire_that_sends_it() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&lh_testkit::anthropic(None))]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["profiles"]["claude"] = json!({"endpoint": format!("{}/claude", peer.url),
            "wire": "anthropic_messages", "model": "claude", "max_tokens": 64});
        lh_testkit::write(&config, file.clone());
        let mut a = Ui::test(&config, &sessions, None, None);
        assert_eq!(
            a.enter("/profile claude"),
            "profile claude\n",
            "free before a turn"
        );
        a.enter("one");
        let path = a.path.clone();
        // The config now runs chat, which takes `none`; the session still
        // sends to Claude, which does not.
        file["default"] = json!("other");
        lh_testkit::write(&config, file);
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
        let frame = log(&path).into_iter().rfind(|r| r["type"] == "frame");
        assert_eq!(frame.unwrap()["effort"], "high");
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn a_switch_to_another_wire_continues_the_session_and_views_follow() {
        let tmp = tempdir();
        let delta = json!({"content":"one","reasoning":"secret thought","reasoning_details":
            [{"type":"reasoning.text","text":"secret thought","signature":"sig"}]});
        let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"stop"}]});
        let usage = json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100}});
        let thought = response(&(events(&[choice, usage]) + "data: [DONE]\n\n"));
        let claude = response(&lh_testkit::anthropic(None));
        let peer = Peer::start(vec![thought, claude.clone(), claude]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["profiles"]["claude"] = json!({"endpoint": format!("{}/claude", peer.url),
            "wire": "anthropic_messages", "model": "claude", "max_tokens": 64});
        lh_testkit::write(&config, file);
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        b.shown();
        // Claude takes reasoning only with its own seal: the chat one is left out.
        let note = "changes endpoint, wire, model, effort, max_tokens, cache_ttl; \
                    re-reads ~1000 tokens; leaves out reasoning from 1 reply";
        let listed = a.list("/profile");
        assert_eq!(listed[0], format!("    claude   claude · {note}"));
        assert_eq!(a.state.question(), None);
        assert_eq!(
            a.confirmed("/profile claude"),
            format!("profile claude; {note}\n")
        );
        a.enter("two");
        // Another view follows the switch, and sends where it went.
        assert!(b.follow());
        assert_eq!(b.cfg.name, "claude");
        b.enter("three");
        assert_eq!((a.path == path, count(&sessions)), (true, 1));
        let frame = log(&path)
            .into_iter()
            .rfind(|r| r["type"] == "frame")
            .unwrap();
        assert_eq!(
            (&frame["endpoint"], &frame["wire"], &frame["model"]),
            (
                &json!(format!("{}/claude", peer.url)),
                &json!("anthropic_messages"),
                &json!("claude")
            )
        );
        let requests = peer.finish();
        assert!(requests[0].head.starts_with("POST /model "));
        for request in &requests[1..] {
            assert!(
                request.head.starts_with("POST /claude "),
                "{}",
                request.head
            );
            let sent: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(sent["max_tokens"], 64);
            assert_eq!(sent["messages"][1]["content"][0]["text"], "one");
            let sent = sent.to_string();
            assert!(
                !sent.contains("secret thought") && !sent.contains("sig\""),
                "{sent}"
            );
        }
    }

    #[test]
    fn profiles_new_and_resume_choose_the_session_and_its_settings() {
        let tmp = tempdir();
        let cost = json!({"prompt_tokens":1000,"completion_tokens":100,"cost":0.0042});
        let replies = [
            reply("one", None, cost),
            text("two"),
            text("three"),
            text("four"),
        ];
        let peer = Peer::start(replies.to_vec());
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        // The fixture profile gives no rates, so the line shows no price,
        // even for a cost the provider itself reported.
        assert!(!ui.state.status(200).text().contains('$'));
        let first = ui.path.clone();
        // Each profile says what switching does to the provider's cache.
        assert_eq!(
            ui.list("/profile"),
            [
                "    far      far · changes endpoint, model, effort; re-reads ~1000 tokens",
                "› * fixture  fixture · keeps cache",
                "    other    other · changes model, effort; re-reads ~1000 tokens, $0.002",
                "3/3",
            ]
        );
        // A switch that costs asks first, with the cost; no keeps everything.
        assert_eq!(ui.enter("/profile oth"), "", "a unique match is enough");
        let question = "profile other: changes model, effort; re-reads ~1000 tokens, $0.002";
        assert_eq!(ui.state.question(), Some(question));
        ui.press(Code::Char('n'));
        assert_eq!(
            (ui.state.question(), ui.cfg.name.as_str()),
            (None, "fixture")
        );
        // Another model at the same endpoint continues the session.
        let shown = ui.confirmed("/profile other");
        let note = "profile other; changes model, effort; re-reads ~1000 tokens, $0.002\n";
        assert_eq!(shown, note);
        assert_eq!(ui.path, first);
        ui.enter("two");
        // Each attempt is priced at the rates of the profile that made it.
        let estimates: Vec<_> = (log(&first).iter())
            .filter(|r| r["type"] == "attempt")
            .map(|r| r["cost_usd_estimate"].clone())
            .collect();
        assert_eq!(estimates, [Value::Null, json!(0.003)]);
        // Another endpoint continues the session too.
        let shown = ui.confirmed("/profile far");
        let note = "profile far; changes endpoint, model; re-reads ~1000 tokens\n";
        assert_eq!(shown, note);
        ui.enter("three");
        assert_eq!(ui.path, first);
        let frames: Vec<_> = (log(&first).iter())
            .filter(|r| r["type"] == "frame")
            .map(|r| (r["endpoint"].clone(), r["model"].clone()))
            .collect();
        let (near, far) = (format!("{}/model", peer.url), format!("{}/far", peer.url));
        let expected = [(&near, "fixture"), (&near, "other"), (&far, "far")];
        assert_eq!(frames, expected.map(|(e, m)| (json!(e), json!(m))));
        // `/new` is named once its first turn creates it.
        assert!(ui.enter("/new planning").starts_with("new session"));
        assert!(!ui.path.exists());
        ui.enter("four");
        let third = ui.path.clone();
        assert_eq!(settings(&third)["name"], "planning");
        // The list, newest first, reads no history.
        let date = line::date(lh_host::clock::TEST_START_MS);
        let (a, c) = (
            session::id::id(&sessions, &third),
            session::id::id(&sessions, &first),
        );
        assert_eq!(
            ui.list("/session"),
            [
                format!("› * planning  {a} · {date} · far"),
                format!("    {c}  {date} · far"),
                "2/2".to_owned(),
            ]
        );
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
        assert!(
            ui.enter(&format!("/session {c}"))
                .ends_with(&format!("session {c}\n"))
        );
        assert_eq!((ui.name.as_deref(), ui.cfg.name.as_str()), (None, "far"));
        // A unique match opens, and an id as typed in any case.
        ui.enter("/session plan");
        assert_eq!(ui.path, third);
        assert!(
            ui.enter(&format!("/session {}", c.to_uppercase()))
                .ends_with(&format!("session {c}\n"))
        );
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
        // Applying the same profile preserves selection. MCP lifetime now
        // belongs to the shared authority, not an otherwise unused UI Arc.
        let selected = ui.path.clone();
        assert_eq!(ui.enter("/profile far"), "profile far\n");
        assert_eq!(ui.path, selected);
        let back = format!("/session {c}");
        for (command, opened) in [("/new", "new session"), (back.as_str(), "session")] {
            assert!(ui.enter(command).contains(opened));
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
        assert!(!reopened.state.status(200).text().contains('$'));
        assert_eq!(count(&sessions), 2);
        let requests = peer.finish();
        let sent: Vec<_> = (requests.iter())
            .map(|r| {
                let path = r.head.split(' ').nth(1).unwrap().to_owned();
                let body = serde_json::from_slice::<Value>(&r.body).unwrap();
                (path, body["model"].clone())
            })
            .collect();
        let expected = [
            ("/model", "fixture"),
            ("/model", "other"),
            ("/far", "far"),
            ("/far", "far"),
        ];
        assert_eq!(sent, expected.map(|(p, m)| (p.to_owned(), json!(m))));
    }

    #[test]
    fn session_takes_an_id_whatever_it_looks_like() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one"), text("two")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        // A session note no longer names a directory: no OS gives one.
        lh_host::file::create_dir(&sessions).unwrap();
        let (padded, three) = (sessions.join("01"), sessions.join("3"));
        Ui::test(&config, &sessions, Some(&padded), None).enter("one");
        let mut ui = Ui::test(&config, &sessions, Some(&three), None);
        ui.enter("two");
        // Newest first, the current one marked and chosen.
        let listed = ui.list("/session");
        assert!(listed[0].starts_with("› * 3  "), "{listed:?}");
        assert!(listed[1].starts_with("    01  "), "{listed:?}");
        // An id is the session of that name, digits or not.
        assert!(ui.enter("/session 01").ends_with("session 01\n"));
        assert_eq!(ui.path, padded);
        assert!(ui.enter("/session 3").ends_with("session 3\n"));
        assert_eq!(ui.path, three);
        // Anything that is not an id is refused as an argument.
        assert!(ui.enter("/session ..").starts_with("InvalidArgument"));
        assert_eq!(ui.path, three);
    }

    #[test]
    fn a_new_session_whose_log_appears_first_is_refused_and_unchanged() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("a")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        lh_host::file::create_dir(&sessions).unwrap();
        let path = sessions.join("k7m2x9qd");
        let mut ui = Ui::test(&config, &sessions, Some(&path), None);
        // Another lh writes the id's log before this view's first turn.
        Ui::test(&config, &sessions, Some(&path), None).enter("other");
        let log = path.join("conversation.jsonl");
        let before = fs::read(&log).unwrap();
        let shown = ui.enter("mine");
        assert!(shown.contains("SessionChanged"), "{shown}");
        assert_eq!(fs::read(&log).unwrap(), before);
        assert_eq!(ui.state.prompt.text, "mine");
    }

    #[test]
    fn a_session_keeps_its_frame_until_the_config_is_applied() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("a"), text("b"), text("c"), text("d")]);
        let rules = tmp.path().join("rules.md");
        fs::write(&rules, "original rules\n").unwrap();
        let extra = json!({"rules": ["rules.md"]});
        let (config, sessions) = setup(tmp.path(), &peer.url, extra);
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        let first = ui.path.clone();
        // A changed config changes no request, nor does a name; each turn
        // says what applying it costs.
        fs::write(&rules, "changed rules\n").unwrap();
        let warning = "config changed: `/profile fixture` applies it \
                       (changes instructions; re-reads ~1000 tokens)";
        assert!(ui.enter("two").contains(warning));
        assert_eq!(ui.enter("/name kept"), "name kept\n");
        // The same profile again applies it, in the same session.
        assert_eq!(
            ui.confirmed("/profile fixture"),
            "profile fixture; changes instructions; re-reads ~1000 tokens\n"
        );
        ui.enter("three");
        assert_eq!(ui.path, first);
        let frames: Vec<_> = (log(&first).iter())
            .filter(|r| r["type"] == "frame")
            .map(|r| r["instructions"].clone())
            .collect();
        assert_eq!(frames, ["original rules\n", "changed rules\n"]);
        // A new session takes today's.
        fs::write(&rules, "newest rules\n").unwrap();
        ui.enter("/new");
        ui.enter("four");
        assert_ne!(ui.path, first);
        let requests = peer.finish();
        let bodies: Vec<Value> = (requests.iter())
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        let system: Vec<_> = (bodies.iter())
            .map(|b| b["messages"][0]["content"].as_str().unwrap())
            .collect();
        assert_eq!(
            system,
            [
                "original rules",
                "original rules",
                "changed rules",
                "newest rules"
            ]
        );
        // Until applied, all but the new messages is the same, byte for byte.
        let (mut before, mut after) = (bodies[0].clone(), bodies[1].clone());
        let (old, new) = (before["messages"].take(), after["messages"].take());
        assert_eq!(before.to_string(), after.to_string());
        assert_eq!(old.as_array().unwrap()[..], new.as_array().unwrap()[..2]);
    }

    #[test]
    fn a_change_here_records_only_its_own_field_over_the_newest_frame() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("a"), text("b"), text("c")]);
        let rules = tmp.path().join("rules.md");
        fs::write(&rules, "original rules\n").unwrap();
        let extra = json!({"rules": ["rules.md"]});
        let (config, sessions) = setup(tmp.path(), &peer.url, extra);
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let newest = || {
            let frame = log(&path).into_iter().rfind(|r| r["type"] == "frame");
            let frame = frame.unwrap();
            (frame["effort"].clone(), frame["instructions"].clone())
        };
        // A config edit waits to be applied: `/effort` records the effort
        // alone, over the frame the session has.
        fs::write(&rules, "changed rules\n").unwrap();
        assert!(a.enter("two").contains("config changed"));
        let shown = a.enter("/effort low");
        assert_eq!(shown, "effort low; may re-read ~1000 tokens\n");
        assert_eq!(newest(), (json!("low"), json!("original rules\n")));
        // Instructions another view edited stay under a change here, made
        // before this view read them; once read, they are no config change.
        let edited = |history: &History| Frame {
            instructions: "mine\n".into(),
            ..history.frame.clone().unwrap()
        };
        let flag = &cancel::CANCELLED;
        session::settle(&path, None, &a.settings(), Some(&edited), flag).unwrap();
        a.enter("/effort default");
        assert_eq!(newest(), (json!("default"), json!("mine\n")));
        // The frame another view settled is read here before the next turn.
        a.read_to_end();
        let shown = a.enter("three");
        assert!(!shown.contains("config changed"), "{shown}");
        // Applying the config says what it changes, and that the edited
        // instructions give way.
        let shown = a.confirmed("/profile fixture");
        assert!(shown.contains("changes instructions;"), "{shown}");
        assert!(shown.contains("edited with ctrl-g give way"), "{shown}");
        assert_eq!(newest(), (json!("default"), json!("changed rules\n")));
        let system: Vec<_> = (peer.finish().iter())
            .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap())
            .map(|b| b["messages"][0]["content"].clone())
            .collect();
        assert_eq!(system, ["original rules", "original rules", "mine"]);
    }

    #[test]
    fn a_failed_reload_keeps_the_last_validated_config_and_resolved_prompts_in_the_runtime() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("answer"), text("summary")]);
        let prompt = tmp.path().join("custom.txt");
        fs::write(&prompt, "custom prompt retained exactly\n").unwrap();
        let (config, sessions) = setup(
            tmp.path(),
            &peer.url,
            json!({
                "rules": [prompt], "compact": [prompt], "resume": [prompt],
                "tool_descriptions": {"shell": prompt, "mcp": prompt, "agent": prompt},
            }),
        );
        let mut ui = Ui::test(&config, &sessions, None, None);
        let expected_shell = lh_host::config::frame(&ui.cfg, &[]).tools[0]["description"].clone();
        fs::remove_file(&config).unwrap();
        fs::remove_file(&prompt).unwrap();
        let shown = ui.enter("one");
        assert!(shown.contains("config not read, the last stays"), "{shown}");
        assert!(shown.contains("answer"), "{shown}");
        let shown = ui.enter("/compact");
        assert!(shown.contains("summary"), "{shown}");
        assert!(!shown.contains("RemoteTurnFailed"), "{shown}");
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            let request: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(
                request["messages"][0]["content"],
                "custom prompt retained exactly"
            );
            assert_eq!(
                request["tools"][0]["function"]["description"],
                expected_shell
            );
        }
        let request: Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(
            request["messages"].as_array().unwrap().last().unwrap()["content"],
            "custom prompt retained exactly\n"
        );
    }

    #[test]
    fn a_session_whose_profile_is_gone_opens_unchanged() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("a")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("/profile other");
        a.enter("one");
        let path = a.path.clone();
        drop(a);
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["profiles"].as_object_mut().unwrap().remove("other");
        lh_testkit::write(&config, file);
        let before = fs::read(path.join("conversation.jsonl")).unwrap();
        let cfg = turn::resume(&config, &path, None, false).unwrap().unwrap();
        assert_eq!(cfg.name, "fixture");
        let mut b = Ui::new(cfg.clone(), &config, &sessions, Clock::test(None)).unwrap();
        b.open(cfg, path.clone(), None).unwrap();
        // Nothing is written, and the note says how to go on.
        assert_eq!(fs::read(path.join("conversation.jsonl")).unwrap(), before);
        let shown = b.shown();
        assert!(
            shown.contains("profile other is not in the config"),
            "{shown}"
        );
        // A change here records only itself.
        b.enter("/name kept");
        let logged = settings(&path);
        assert_eq!(
            (&logged["profile"], &logged["name"]),
            (&json!("other"), &json!("kept"))
        );
        let frames: Vec<_> = (log(&path).into_iter())
            .filter(|r| r["type"] == "frame")
            .map(|r| r["model"].clone())
            .collect();
        assert_eq!(frames, ["other"]);
        peer.finish();
    }

    #[test]
    fn resume_keeps_a_hidden_profile_and_the_own_pick_skips_hidden_ones() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("a")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("/profile other");
        a.enter("one");
        let path = a.path.clone();
        drop(a);
        // The session's last profile is hidden: it still continues there.
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["profiles"]["other"]["hidden"] = json!(true);
        lh_testkit::write(&config, file.clone());
        let cfg = turn::resume(&config, &path, None, false).unwrap().unwrap();
        assert_eq!(cfg.name, "other");
        // Gone, with no default: the own pick is the first by name not hidden.
        file["profiles"].as_object_mut().unwrap().remove("other");
        file.as_object_mut().unwrap().remove("default");
        file["profiles"]["far"]["hidden"] = json!(true);
        lh_testkit::write(&config, file);
        let cfg = turn::resume(&config, &path, None, false).unwrap().unwrap();
        assert_eq!(cfg.name, "fixture");
        peer.finish();
    }

    #[test]
    fn a_prompt_past_the_tier_is_priced_at_its_rates() {
        let tmp = tempdir();
        let peer = Peer::start([text("one"), text("two")].to_vec());
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["profiles"]["other"]["cost"]["above"] =
            json!({"tokens": 999, "input_usd_per_million": 4.0, "output_usd_per_million": 20.0});
        lh_testkit::write(&config, file);
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        // The last prompt, 1000 tokens, is past the tier: both the re-read
        // and the next attempt use its rates.
        assert_eq!(
            ui.confirmed("/profile other"),
            "profile other; changes model, effort; re-reads ~1000 tokens, $0.004\n"
        );
        ui.enter("two");
        let estimates: Vec<_> = (log(&ui.path).iter())
            .filter(|r| r["type"] == "attempt")
            .map(|r| r["cost_usd_estimate"].clone())
            .collect();
        assert_eq!(estimates, [Value::Null, json!(0.006)]);
        peer.finish();
    }

    #[test]
    fn an_attempt_is_priced_only_at_rates_for_its_model() {
        let tmp = tempdir();
        let usage = json!({"prompt_tokens":1000,"completion_tokens":100});
        let replies = [
            reply("a", None, usage.clone()),
            reply("b", None, usage.clone()),
            reply("c", None, usage),
        ];
        let peer = Peer::start(replies.to_vec());
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({"default": "other"}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        // The config names another model, not yet applied: its rates are not
        // the price of the model the request goes to.
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["profiles"]["other"]["model"] = json!("renamed");
        lh_testkit::write(&config, file);
        ui.enter("two");
        ui.confirmed("/profile other");
        ui.enter("three");
        let estimates: Vec<_> = (log(&ui.path).iter())
            .filter(|r| r["type"] == "attempt")
            .map(|r| r["cost_usd_estimate"].clone())
            .collect();
        assert_eq!(estimates, [json!(0.003), Value::Null, json!(0.003)]);
        let models: Vec<_> = (peer.finish().iter())
            .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap()["model"].clone())
            .collect();
        assert_eq!(models, ["other", "other", "renamed"]);
    }

    #[test]
    fn prompts_sent_during_a_turn_join_it_and_a_cancel_returns_the_rest() {
        let tmp = tempdir();
        let replies = [calls("true"), text("a"), text("b")];
        // Each reply waits for a go, so prompts come while it is pending.
        let (arrived, arrivals) = mpsc::channel();
        let (go, gate) = mpsc::channel();
        let peer = Peer::serve(3, move |n, stream| {
            let _ = arrived.send(n);
            if gate.recv_timeout(HANG).is_ok() {
                let _ = std::io::Write::write_all(stream, &replies[n]);
            }
        });
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        let at = |ui: &mut Ui<'_>, n: usize| assert_eq!(ui.pump(|_| arrivals.try_recv().ok()), n);
        ui.key("first");
        at(&mut ui, 0);
        // Sent before a call: it goes in after the call, at the next request.
        ui.key("second");
        ui.key("/name during");
        assert!(ui.shown().ends_with("name during\n"));
        go.send(()).unwrap();
        at(&mut ui, 1);
        // Sent before the reply that would end the turn: the turn goes on.
        ui.key("third");
        go.send(()).unwrap();
        at(&mut ui, 2);
        ui.key("fourth");
        assert!(
            !ui.act(Action::Cancel, &mut terminal::tests::undrawn())
                .unwrap()
        );
        ui.pump(|ui| (!ui.working() && ui.state.activity.is_none()).then_some(()));
        ui.shown_until(|shown| shown.contains("returned 1 queued prompt"));
        assert_eq!(ui.state.prompt.text, "fourth");
        drop(go);
        let requests = peer.finish();
        assert!(body(&requests[1]).contains("second") && !body(&requests[1]).contains("third"));
        assert!(body(&requests[2]).contains("third"));
        let log = log(&ui.path);
        let users: Vec<_> = (log.iter())
            .filter(|r| r["message"]["role"] == "user")
            .map(|r| r["message"]["content"].as_str().unwrap())
            .collect();
        assert_eq!(users, ["first", "second", "third"]);
        // The name given during the turn went in as it ended.
        assert_eq!(settings(&ui.path)["name"], "during");
    }

    #[test]
    fn empty_enter_interrupts_a_response_and_sends_every_queued_prompt_once() {
        let tmp = tempdir();
        let (arrived, arrivals) = mpsc::channel();
        let peer = Peer::serve(2, move |n, stream| {
            arrived.send(n).unwrap();
            if n == 0 {
                // No reply or timer releases this request: only cancellation.
                lh_testkit::until_closed(stream, || {});
            } else {
                std::io::Write::write_all(stream, &text("done")).unwrap();
            }
        });
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.key("first");
        assert_eq!(ui.pump(|_| arrivals.try_recv().ok()), 0);
        ui.pump(|ui| {
            let rule = ui.state.top_rule().text();
            rule.contains("requested").then_some(())
        });
        assert!(!ui.state.top_rule().text().contains("generating"));
        ui.key("second\nwhole message");
        ui.key("third");
        ui.press(Code::Enter);
        assert_eq!(ui.state.activity, Some("interrupting"));
        assert!(
            ui.worker.as_ref().unwrap().stopped(),
            "ignore buffered old approvals until the successor is observed"
        );
        // The queued prompts go as the turn ends; this view learns the
        // successor runs from its next poll, which is what clears the
        // interrupted run's cancellation.
        ui.pump(|ui| {
            let idle = !ui.working() && ui.state.activity.is_none();
            let stopped = ui.worker.as_ref().is_some_and(Worker::stopped);
            (idle && !stopped).then_some(())
        });
        assert!(
            !ui.state
                .input(20)
                .0
                .iter()
                .any(|line| line.text().starts_with("» "))
        );
        assert!(!ui.shown().contains("returned"));
        assert!(
            !ui.worker.as_ref().unwrap().stopped(),
            "live {:?} target {:?} activity {:?}",
            ui.worker.as_ref().unwrap().live(),
            ui.worker.as_ref().unwrap().run(),
            ui.state.activity
        );
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        let request: Value = serde_json::from_slice(&requests[1].body).unwrap();
        let users: Vec<_> = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert_eq!(users, ["first", "second\nwhole message", "third"]);
        let records = log(&ui.path);
        let users: Vec<_> = records
            .iter()
            .filter(|r| r["message"]["role"] == "user")
            .map(|r| r["message"]["content"].as_str().unwrap())
            .collect();
        assert_eq!(users, ["first", "second\nwhole message", "third"]);
        assert_eq!(records.iter().filter(|r| r["type"] == "started").count(), 2);
    }

    #[test]
    fn empty_enter_cancels_a_running_command_before_sending_the_queue() {
        let Some(shell) = lh_testkit::bash() else {
            eprintln!("skip: bash is unavailable for the command-cancellation fixture");
            return;
        };
        let tmp = tempdir();
        let fifo =
            std::ffi::CString::new(tmp.path().join("wait").as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: fifo is a NUL-terminated path in this test's private directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // A command has no directory of its own: it writes where lh runs.
        let command = format!(
            "printf ready > {0}/started; read value < {0}/wait; printf wrong > {0}/completed",
            tmp.path().display()
        );
        let peer = Peer::start(vec![calls(&command), text("done")]);
        let (config, sessions) = setup(
            tmp.path(),
            &peer.url,
            json!({
                "environment": [shell, "-c"], "policy": {"shell": "allow"}
            }),
        );
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.cfg.variables = Arc::new(executor::Variables::new(vec![
            ("HOME".into(), tmp.path().into()),
            ("XDG_CONFIG_HOME".into(), tmp.path().join("config").into()),
            ("XDG_STATE_HOME".into(), tmp.path().join("state").into()),
            ("XDG_CACHE_HOME".into(), tmp.path().join("cache").into()),
        ]));
        let seen = ui.worker.as_ref().map(Worker::seen);
        let worker = ui.worker.as_mut().unwrap();
        worker
            .start(&ui.cfg, Task::Prompt("first".into()), seen)
            .unwrap();
        ui.state.activity = Some("working");
        ui.state.since = Some(ui.clock.moment_at(worker.started));
        ui.pump(|_| tmp.path().join("started").is_file().then_some(()));
        ui.key("second");
        ui.key("third");
        ui.press(Code::Enter);
        ui.pump(|ui| (!ui.working() && ui.state.activity.is_none()).then_some(()));
        assert!(!tmp.path().join("completed").exists());
        assert!(
            !ui.state
                .input(20)
                .0
                .iter()
                .any(|line| line.text().starts_with("» "))
        );
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        let request: Value = serde_json::from_slice(&requests[1].body).unwrap();
        let messages = request["messages"].as_array().unwrap();
        let users: Vec<_> = messages
            .iter()
            .filter(|m| m["role"] == "user")
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert_eq!(users, ["first", "second", "third"]);
        assert!(
            log(&ui.path)
                .iter()
                .any(|r| r["message"]["result"]["status"] == "cancelled")
        );
    }

    #[test]
    fn rewind_and_compact_edit_the_conversation() {
        let tmp = tempdir();
        let replies = [
            "alpha",
            "beta",
            "gamma",
            "first summary",
            "delta",
            "second summary",
            "e",
        ];
        let peer = Peer::start(replies.map(|r| text(&format!("{r} reply"))).to_vec());
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        assert_eq!(ui.enter("/rewind"), "NothingToRewind");
        assert!(ui.enter("/compact").contains("NothingToCompact"));
        ui.enter("alpha 3");
        ui.enter("beta");
        // The last prompt and what followed go; the prompt holds it again.
        assert_eq!(
            ui.list("/rewind"),
            [
                "›   beta     drops 1 prompt",
                "    alpha 3  drops 2 prompts",
                "2/2"
            ],
            "newest first, each with what it drops"
        );
        // A count is never matched against the prompts' text.
        assert_eq!(ui.enter("/rewind 3"), "NothingToRewind");
        ui.key("/rewind");
        ui.press(Code::Enter);
        let shown = ui.shown();
        assert!(
            shown.ends_with("rewound 1 prompt; the model no longer sees them\n"),
            "{shown}"
        );
        assert!(!shown.contains("beta reply"), "{shown}");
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
    fn remove_hides_the_session_and_starts_a_new_one() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        ui.enter("/name plan");
        let old = ui.path.clone();
        let id = session::id::id(&sessions, &old);
        assert!(old.join("conversation.jsonl").is_file());
        // A child session goes with it, and the question counts them.
        let child = old.join("agents").join("review");
        lh_host::file::create_dir(&child).unwrap();
        // Nothing goes until the question is answered, and no keeps it.
        let question =
            format!("remove session {id} and 1 child session from the list: their files stay");
        assert_eq!(ui.enter("/remove"), "");
        assert_eq!(ui.state.question(), Some(question.as_str()));
        ui.press(Code::Char('n'));
        assert!(!old.join(session::REMOVED).exists());
        let shown = ui.confirmed("/remove");
        let new = ui.path.clone();
        let new_id = session::id::id(&sessions, &new);
        assert_ne!(new, old);
        // Marked, never deleted: the session, its log and its child stay.
        assert!(old.join("conversation.jsonl").is_file());
        assert!(old.join(session::REMOVED).is_file());
        assert!(child.join(session::REMOVED).is_file());
        assert!(!new.exists(), "a new session is written by its first turn");
        assert_eq!(ui.name, None, "the name went with the session");
        assert_eq!(ui.state.meta.id, new_id);
        assert!(shown.contains(&format!("new session {new_id}")), "{shown}");
        assert!(
            shown.ends_with(&format!("removed session {id}: its files stay\n")),
            "{shown}"
        );
        // The next turn writes the new session, and the old one stays listed
        // nowhere while its files stay readable.
        ui.enter("two");
        assert!(new.join("conversation.jsonl").is_file());
        assert!(!ui.list("/session").iter().any(|row| row.contains(&id)));
        peer.finish();
    }

    #[test]
    fn remove_leaves_a_session_lh_did_not_make_and_one_with_no_log() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        // Nothing was written, so there is nothing to delete.
        assert_eq!(
            ui.enter("/remove"),
            "nothing to remove: this session has no log\n"
        );
        assert!(!ui.path.exists());
        ui.enter("one");
        let old = ui.path.clone();
        drop(ui);
        // A session opened by its own path is not under the sessions root.
        let outside = tmp.path().join("mine");
        fs::rename(&old, &outside).unwrap();
        let mut ui = Ui::test(&config, &sessions, Some(&outside), None);
        ui.shown();
        assert_eq!(
            ui.enter("/remove"),
            "not removed: this session is outside the sessions root\n"
        );
        assert!(outside.join("conversation.jsonl").is_file());
        assert_eq!(ui.path, outside);
        peer.finish();
    }

    #[test]
    fn remove_needs_the_log_free() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        let log = fs::File::open(ui.path.join("conversation.jsonl")).unwrap();
        assert!(file::lock(&log).unwrap());
        assert_eq!(ui.enter("/remove"), "Busy");
        assert!(ui.path.exists());
        file::unlock(&log);
        assert_eq!(ui.enter("/remove"), "", "the question waits once it can");
        peer.finish();
    }

    #[test]
    fn an_explicit_compaction_rejects_tools_and_returns_to_idle() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("first"), calls("true"), text("later")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("first");
        let shown = ui.enter("/compact");
        assert!(shown.contains("SummaryToolCall"), "{shown}");
        assert!(ui.state.activity.is_none());
        let records = log(&ui.path);
        assert!(!records.iter().any(|r| r["type"] == "policy"));
        assert!(records.iter().all(|r| {
            r["message"]["tool_calls"]
                .as_array()
                .is_none_or(Vec::is_empty)
        }));
        ui.enter("new work");
        let requests = peer.finish();
        assert_eq!(requests.len(), 3);
        assert!(body(&requests[2]).contains("new work"));
        assert!(!body(&requests[2]).contains("Replace the conversation above"));
    }

    #[test]
    fn empty_enter_interrupts_startup_compaction_and_preserves_the_initial_prompt() {
        let tmp = tempdir();
        let (arrived, arrivals) = mpsc::channel();
        let peer = Peer::serve(3, move |n, stream| {
            if n == 1 {
                arrived.send(()).unwrap();
                // The startup summary never ends naturally.
                lh_testkit::until_closed(stream, || {});
            } else {
                std::io::Write::write_all(
                    stream,
                    &text(if n == 0 { "seed answer" } else { "done" }),
                )
                .unwrap();
            }
        });
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({"compact_threshold": 100}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("seed");
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ui.key("initial waiting for compaction");
            ui.pump(|_| arrivals.try_recv().ok());
            // Provider arrival can precede the foreground applying its event.
            ui.pump(|ui| (ui.state.activity == Some("compacting")).then_some(()));
            ui.key("queued one");
            ui.key("queued two");
            ui.press(Code::Enter);
            assert_eq!(ui.state.activity, Some("interrupting"));
            ui.pump(|ui| (!ui.working() && ui.state.activity.is_none()).then_some(()));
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
        let request: Value = serde_json::from_slice(&requests[2].body).unwrap();
        let users: Vec<_> = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap())
            .collect();
        assert_eq!(
            users,
            [
                "seed",
                "initial waiting for compaction",
                "queued one",
                "queued two"
            ]
        );
        let records = log(&ui.path);
        let users: Vec<_> = records
            .iter()
            .filter(|r| r["message"]["role"] == "user" && r["message"]["prompt"].is_null())
            .map(|r| r["message"]["content"].as_str().unwrap())
            .collect();
        assert_eq!(
            users,
            [
                "seed",
                "initial waiting for compaction",
                "queued one",
                "queued two"
            ]
        );
    }

    #[test]
    fn an_explicit_compaction_delivers_queued_work_only_after_the_summary() {
        let tmp = tempdir();
        let (arrived, arrivals) = mpsc::channel();
        let (go, gate) = mpsc::channel();
        let replies = [text("first"), text("summary"), text("continued")];
        let peer = Peer::serve(3, move |n, stream| {
            if n == 1 {
                arrived.send(()).unwrap();
                gate.recv_timeout(HANG).unwrap();
            }
            let _ = std::io::Write::write_all(stream, &replies[n]);
        });
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("first");
        ui.key("/compact");
        ui.pump(|_| arrivals.try_recv().ok());
        ui.key("continue explicitly\nkeep the second line");
        go.send(()).unwrap();
        ui.pump(|ui| (!ui.working() && ui.state.activity.is_none()).then_some(()));
        assert!(ui.state.activity.is_none());
        let requests = peer.finish();
        assert_eq!(requests.len(), 3);
        assert!(!body(&requests[1]).contains("continue explicitly"));
        assert!(body(&requests[2]).contains("continue explicitly\\nkeep the second line"));
        assert!(!body(&requests[2]).contains("\"content\":\"first\""));
        let records = log(&ui.path);
        let edit = records.iter().position(|r| r["type"] == "edit").unwrap();
        let queued = records
            .iter()
            .position(|r| r["message"]["content"] == "continue explicitly\nkeep the second line")
            .unwrap();
        assert!(edit < queued);
        assert!(!records.iter().any(|r| r["message"]["prompt"] == "resume"));
    }

    #[test]
    fn automatic_midturn_compaction_resumes_before_delivering_queued_work() {
        let tmp = tempdir();
        let (arrived, arrivals) = mpsc::channel();
        let (go, gate) = mpsc::channel();
        let replies = [calls("true"), text("summary"), text("continued")];
        let peer = Peer::serve(3, move |n, stream| {
            if n == 1 {
                arrived.send(()).unwrap();
                gate.recv_timeout(HANG).unwrap();
            }
            let _ = std::io::Write::write_all(stream, &replies[n]);
        });
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({"compact_threshold":2}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.key("first");
        ui.pump(|_| arrivals.try_recv().ok());
        ui.key("queued work\nsecond line");
        go.send(()).unwrap();
        ui.pump(|ui| (!ui.working() && ui.state.activity.is_none()).then_some(()));
        assert!(ui.state.activity.is_none());
        let requests = peer.finish();
        assert_eq!(requests.len(), 3);
        assert!(!body(&requests[1]).contains("queued work"));
        let sent: Value = serde_json::from_slice(&requests[2].body).unwrap();
        let messages = sent["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[2]["content"], "summary");
        assert_eq!(messages[3]["content"], lh_host::config::RESUME);
        assert_eq!(messages[4]["content"], "queued work\nsecond line");
        let records = log(&ui.path);
        let edit = records.iter().position(|r| r["type"] == "edit").unwrap();
        let resume = records
            .iter()
            .position(|r| r["message"]["prompt"] == "resume")
            .unwrap();
        let queued = records
            .iter()
            .position(|r| r["message"]["content"] == "queued work\nsecond line")
            .unwrap();
        assert!(edit < resume && resume < queued);
    }

    #[test]
    fn cancelling_a_summary_restores_history_and_returns_full_queued_input() {
        let tmp = tempdir();
        let (arrived, arrivals) = mpsc::channel();
        let peer = Peer::serve(3, move |n, stream| {
            if n == 1 {
                arrived.send(()).unwrap();
                lh_testkit::until_closed(stream, || {});
            } else {
                let _ = std::io::Write::write_all(stream, &text("answer"));
            }
        });
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("first");
        ui.key("/compact");
        ui.pump(|_| arrivals.try_recv().ok());
        ui.key("undelivered\nfull text");
        ui.act(Action::Cancel, &mut terminal::tests::undrawn())
            .unwrap();
        ui.pump(|ui| (!ui.working() && ui.state.activity.is_none()).then_some(()));
        ui.settled();
        assert_eq!(ui.state.prompt.text, "undelivered\nfull text");
        assert!(ui.state.activity.is_none());
        assert!(log(&ui.path).contains(&json!({"type":"edit","messages":[0,1,2]})));
        ui.enter("recovered");
        let requests = peer.finish();
        assert!(body(&requests[2]).contains("first"));
        assert!(body(&requests[2]).contains("recovered"));
        assert!(!body(&requests[2]).contains("undelivered"));
        assert!(!body(&requests[2]).contains("Replace the conversation above"));
    }

    #[test]
    fn every_view_follows_the_log_and_a_prompt_answers_only_what_it_saw() {
        let tmp = tempdir();
        let replies = ["first", "second", "third", "fourth"].map(text);
        let peer = Peer::start(replies.to_vec());
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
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
        assert!(shown.contains("effort low\n"), "{shown}");
        assert_eq!(b.state.meta.head, "fixture low");
        assert!(!b.follow());
        // A prompt sent before the view read what changed answers nothing,
        // and comes back once the change is shown.
        b.enter("three");
        let shown = a.enter("four");
        assert!(shown.contains("the prompt is back") && shown.contains("SessionChanged"));
        assert_eq!(a.state.prompt.text, "four");
        // A runtime resync may already have shown the new history while
        // reporting refusal. Otherwise the ordinary tail reader supplies it.
        a.follow();
        let followed = a.shown();
        assert_eq!((shown + &followed).matches("three\n\nthird\n").count(), 1);
        assert!(a.enter("four").contains("fourth"));
        // Settings this view cannot take are noted, and its own kept.
        let mut taken = a.settings();
        (taken.name, taken.profile) = (Some("shared".into()), "gone".into());
        session::settle(&path, None, &taken, None, &cancel::CANCELLED).unwrap();
        assert!(a.follow());
        let shown = a.shown();
        assert_eq!(
            shown,
            "name shared\nprofile gone not followed: UnknownProfile\n"
        );
        assert_eq!(
            (a.name.as_deref(), a.cfg.name.as_str()),
            (Some("shared"), "fixture")
        );
        // During another's turn the picker lists the session and opens it,
        // and a prompt here is refused.
        let turn = session::Session::existing(&path).unwrap();
        assert!(a.list("/session")[0].starts_with("› * shared"));
        assert!(a.enter("/session shared").contains("four"));
        assert!(a.enter("five").contains("failed: SessionBusy"));
        assert_eq!(a.state.prompt.text, "five");
        drop(turn);
        // Another view shows that turn too, as its own reader reaches it: a
        // read no edit below can be ordered against, so wait for its rows.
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
        assert!(
            shown.lines().any(|row| row == "three")
                && shown.lines().any(|row| row == "third")
                && !shown.contains("fourth"),
            "{shown}"
        );
        // A log that no longer goes on from what was read is shown again.
        let log = path.join("conversation.jsonl");
        let len = fs::metadata(&log).unwrap().len();
        fs::OpenOptions::new()
            .write(true)
            .open(&log)
            .unwrap()
            .set_len(len - 1)
            .unwrap();
        let shown = b.shown_until(|shown| shown.lines().any(|row| row == note));
        assert!(shown.contains(note), "{shown}");
        assert_eq!(peer.finish().len(), 4);
    }

    #[test]
    fn a_view_shows_a_turn_another_view_runs_until_the_writer_lets_go() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        b.shown();
        assert_eq!(b.state.activity, None);
        // Another view of the session runs a turn: the log ends in a
        // `Started` and the session is held.
        let mut turn = session::Session::existing(&path).unwrap();
        turn.load(&cancel::CANCELLED).unwrap();
        let at_ms = b.clock.wall_ms();
        turn.append(Record::Started { at_ms }).unwrap();
        assert!(b.follow());
        assert_eq!(b.state.activity, Some("working"));
        assert!(b.state.following);
        // Started proves a busy turn, not a model request: the phase is the
        // top rule's, never a row.
        b.state.local.width = 60;
        b.clock.advance(Duration::from_secs(75));
        let phase = b.state.top_rule().text();
        assert!(phase.contains("working 1m15s"), "{phase:?}");
        let live: Vec<String> = (b.state.tail().iter())
            .map(crate::ui::line::Line::text)
            .collect();
        assert!(
            !live.iter().any(|row| row.contains("working 1m15s")),
            "{live:?}"
        );
        // The writer let go without a `Done`: nothing runs any more.
        drop(turn);
        assert!(b.follow());
        assert_eq!(b.state.activity, None);
        assert!(!b.state.following);
    }

    #[test]
    fn cancelling_a_turn_this_view_does_not_own_names_the_process_that_can() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        b.shown();
        // A turn inside another process's runtime: this view sees its
        // `Started` and its writer, and owns neither.
        let mut turn = session::Session::existing(&path).unwrap();
        turn.load(&cancel::CANCELLED).unwrap();
        turn.append(Record::Started {
            at_ms: b.clock.wall_ms(),
        })
        .unwrap();
        assert!(b.follow());
        assert!(b.state.following);
        b.cancel();
        let shown = b.shown();
        assert!(
            shown.contains("another lh process runs this turn; this view cannot stop it"),
            "{shown}"
        );
        assert_eq!(
            b.state.activity,
            Some("working"),
            "nothing accepted the stop, so nothing may claim to be cancelling"
        );
        drop(turn);
    }

    #[test]
    fn a_failed_follow_keeps_the_length_so_the_next_prompt_is_checked() {
        use std::io::Write;
        let tmp = tempdir();
        // One reply: the refused prompt must not reach the peer.
        let peer = Peer::start(vec![text("one")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let log = path.join("conversation.jsonl");
        let seen = fs::metadata(&log).unwrap().len();
        // A damaged line from another program: this view cannot read on, and
        // says so once.
        let mut damage = fs::OpenOptions::new().append(true).open(&log).unwrap();
        damage.write_all(b"not a record\n").unwrap();
        assert!(a.follow());
        assert!(a.shown().contains("the log can no longer be followed"));
        assert!(!a.follow());
        // The log then differs from what this view read, and goes on from
        // its last whole record. The prompt is refused, not answered.
        fs::OpenOptions::new()
            .write(true)
            .open(&log)
            .unwrap()
            .set_len(seen)
            .unwrap();
        let mut taken = a.settings();
        taken.name = Some("shared".into());
        session::settle(&path, None, &taken, None, &cancel::CANCELLED).unwrap();
        let shown = a.enter("two");
        assert!(shown.contains("SessionChanged"), "{shown}");
        assert_eq!(a.state.prompt.text, "two");
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn a_log_that_vanishes_is_read_whole_and_noted_once() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let mut b = Ui::test(&config, &sessions, Some(&path), None);
        b.shown();
        fs::remove_dir_all(&path).unwrap();
        assert!(b.follow());
        let shown = b.shown();
        assert!(
            shown.contains("the log can no longer be followed"),
            "{shown}"
        );
        assert!(!b.follow());
        assert_eq!(b.shown(), "");
        // A prompt is refused, and starts no session in its place.
        assert!(b.enter("two").contains("SessionChanged"));
        assert_eq!(b.state.prompt.text, "two");
        assert!(!path.exists());
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn a_view_records_only_the_settings_changed_in_it() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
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
        assert_eq!(
            (logged["name"].as_str(), logged["effort"].as_str()),
            (Some("shared"), Some("low"))
        );
        // The change the other view made reached this one, and its own came
        // after the reading of it.
        assert!(shown.contains("effort low"), "{shown}");
        assert!(b.follow());
        assert_eq!(b.name.as_deref(), Some("shared"));
        // A profile this view cannot take is never written back: not on
        // quit, which settles, nor with a change made here.
        let mut gone = a.settings();
        gone.profile = "gone".into();
        session::settle(&path, None, &gone, None, &cancel::CANCELLED).unwrap();
        assert!(a.follow());
        assert!(a.shown().contains("profile gone not followed"));
        a.settle();
        assert_eq!(settings(&path)["profile"], "gone");
        a.enter("/name other");
        let logged = settings(&path);
        assert_eq!(
            (logged["profile"].as_str(), logged["name"].as_str()),
            (Some("gone"), Some("other"))
        );
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn a_prompt_refused_while_busy_is_shown_once_when_sent_again() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one"), text("two")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({}));
        let mut a = Ui::test(&config, &sessions, None, None);
        a.enter("one");
        let path = a.path.clone();
        let busy = session::Session::existing(&path).unwrap();
        let shown = a.enter("hi");
        assert!(shown.contains("failed: SessionBusy"), "{shown}");
        assert!(!shown.lines().any(|line| line == "hi"), "{shown}");
        assert_eq!(a.state.prompt.text, "hi");
        drop(busy);
        let shown = a.enter("hi");
        assert_eq!(
            shown.lines().filter(|line| *line == "hi").count(),
            1,
            "{shown}"
        );
        assert!(shown.contains("two"), "{shown}");
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn profile_previews_check_target_media_without_writes_or_requests() {
        use lh_core::conversation::{Message, Role};
        let tmp = tempdir();
        let peer = Peer::start(vec![text("one")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, json!({"media":["image/png"]}));
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["profiles"]["other"]["media"] = json!(["image/jpeg"]);
        lh_testkit::write(&config, file);
        fs::write(tmp.path().join("shot.png"), png()).unwrap();
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.state.host.cwd = tmp.path().to_owned();
        ui.enter("hi");
        let history = session::history(&ui.path, &cancel::CANCELLED).unwrap();
        let media = attach(
            "shot.png",
            &ui.state.host.cwd,
            &ui.cfg.profile.media,
            &ui.path,
        )
        .unwrap();
        let mut look = Message::text(Role::User, "look".into());
        look.files = vec![media.clone()];
        let mut entries: Vec<_> = (0..history.messages.len()).map(Entry::Keep).collect();
        entries.push(Entry::New(Box::new(look)));
        session::edit(&ui.path, &history.messages, entries, &cancel::CANCELLED).unwrap();
        assert!(ui.follow());
        ui.shown();
        let log = ui.path.join("conversation.jsonl");
        let before = fs::read(&log).unwrap();
        let profiles = ui.list("/profile");
        let other = profiles.iter().find(|line| line.contains("other")).unwrap();
        assert!(
            other.contains("cannot send: UnsupportedMedia"),
            "{profiles:?}"
        );
        assert!(!other.contains(&tmp.path().display().to_string()));
        assert_eq!(fs::read(&log).unwrap(), before);
        assert_eq!(ui.enter("/profile other"), "");
        assert!(ui.state.question().is_some());
        ui.press(Code::Esc);
        assert_eq!(fs::read(&log).unwrap(), before);
        fs::remove_file(ui.path.join(media.file())).unwrap();
        let profiles = ui.list("/profile");
        let current = profiles
            .iter()
            .find(|line| line.contains("fixture"))
            .unwrap();
        assert!(
            current.contains("cannot send: MissingMedia"),
            "{profiles:?}"
        );
        assert!(!current.contains(&tmp.path().display().to_string()));
        assert_eq!(fs::read(&log).unwrap(), before);
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn a_file_the_user_attached_is_input_by_its_name() {
        use lh_core::conversation::{Message, Role};
        let tmp = tempdir();
        let arguments = json!({
            "command": format!("cmp - {}/shot.png && echo same", tmp.path().display()),
            "input": "shot.png"
        });
        let call = json!({"index":0,"id":"read","type":"function",
            "function":{"name":"shell","arguments":arguments.to_string()}});
        let delta = json!({"content": "", "tool_calls": [call]});
        let choice = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"tool_calls"}]});
        let read = response(&(events(&[choice]) + "data: [DONE]\n\n"));
        let peer = Peer::start(vec![text("one"), read, text("two")]);
        // The command runs through the POSIX shell, as the binary fixtures do.
        let extra = json!({"policy": {"shell": "allow"}, "media": ["image/png"],
            "environment": ["/bin/sh", "-c"]});
        let (config, sessions) = setup(tmp.path(), &peer.url, extra);
        fs::write(tmp.path().join("shot.png"), png()).unwrap();
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.state.host.cwd = tmp.path().to_owned();
        ui.enter("hi");
        // The user adds the file in the editor, under a block of their own.
        let history = session::history(&ui.path, &cancel::CANCELLED).unwrap();
        let mut look = Message::text(Role::User, "look".into());
        let kinds = &ui.cfg.profile.media;
        look.files = vec![attach("shot.png", &ui.state.host.cwd, kinds, &ui.path).unwrap()];
        let mut entries: Vec<_> = (0..history.messages.len()).map(Entry::Keep).collect();
        entries.push(Entry::New(Box::new(look)));
        let messages = &history.messages;
        session::edit(&ui.path, messages, entries, &cancel::CANCELLED).unwrap();
        assert!(ui.follow());
        ui.enter("compare it");
        let requests = peer.finish();
        assert!(body(&requests[2]).contains(r#""content":"exit 0\n\nsame\n""#));
    }

    /// A session log at `path`, past its header and frame.
    fn session_log(path: &std::path::Path) -> super::session::Session {
        let mut log = super::session::Session::open(path).unwrap().0;
        log.start(
            lh_core::record::Header {
                environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
                created_ms: 0,
            },
            lh_core::record::Frame {
                endpoint: "http://127.0.0.1:1/model".into(),
                wire: lh_core::wire::Wire::ChatCompletions,
                model: "fixture".into(),
                effort: None,
                max_tokens: None,
                instructions: "fixture instructions\n".into(),
                tools: Vec::new(),
                extra_body: None,
                cache_ttl: None,
            },
        )
        .unwrap();
        log
    }
    #[test]
    fn a_backfilled_row_equals_the_row_a_replay_builds() {
        use lh_core::conversation::{Message, Role};
        use lh_host::clock::Clock;
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut log = session_log(&path);
        for n in 0..12 {
            let message = Message::text(Role::User, format!("q{n}"));
            log.append(Record::Message { message }).unwrap();
            let reply = format!(
                "## a{n}\n\n- one\n- tw`o`\n\n| a | b |\n|---|---|\n| 1 | {n} |\n\n```rust\nlet x = {n};\n```\n"
            );
            let message = Message::text(Role::Assistant, reply);
            log.append(Record::Message { message }).unwrap();
        }
        let end = log.bytes();
        drop(log);

        let mut state = State::new(Meta::default(), Host::default(), Clock::test(None));
        state.local.width = 40;
        // The whole log, as a replay reads it.
        let whole: Vec<Record> = (session::range(&path, 0, end).unwrap())
            .into_iter()
            .map(|(_, record)| record)
            .collect();
        let expected: Vec<String> = (state.fold(&whole)).iter().map(Row::text).collect();

        // The same log read back in 4 KiB chunks, as the reader scrolling to
        // the top reads it, and joined as the window joins them.
        let mut window = state;
        let mut at = end;
        while at > 0 {
            let begin = at.saturating_sub(4096);
            match backfilled(&path, &window, begin, at).unwrap() {
                Some((start, rows)) => {
                    window.core.prepend(rows, start);
                    at = start;
                }
                None => {
                    window.core.retract(begin);
                    at = begin;
                }
            }
        }
        let texts: Vec<String> = (window.core.body.iter()).map(Row::text).collect();
        assert_eq!(texts, expected);
    }
    #[test]
    fn a_session_longer_than_the_row_budget_scrolls_to_its_first_prompt() {
        use lh_core::conversation::{Message, Role};
        use lh_host::clock::Clock;
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let mut log = session_log(&path);
        for n in 0..60 {
            let message = Message::text(Role::User, format!("q{n}"));
            log.append(Record::Message { message }).unwrap();
            let reply = format!("a{n} {}", "x".repeat(240));
            let message = Message::text(Role::Assistant, reply);
            log.append(Record::Message { message }).unwrap();
        }
        let end = log.bytes();
        drop(log);
        let mut state = State::new(Meta::default(), Host::default(), Clock::test(None));
        state.local.width = 40;
        // The view as it opens: the newest rows, folded, at a budget far
        // under the session's size.
        let mut window = state;
        window.core.window = 4096;
        let (at, rows) = backfilled(&path, &window, end.saturating_sub(4096), end)
            .unwrap()
            .unwrap();
        window.core.prepend(rows, at);
        // The reader at the oldest row kept asks for more, and the view reads
        // the log back a chunk at a time until the session's first prompt is
        // in it, keeping no more than the budget as it goes.
        while window.core.start() > 0 {
            let end = window.core.start();
            let begin = end.saturating_sub(4096);
            match backfilled(&path, &window, begin, end).unwrap() {
                Some((at, rows)) => window.core.prepend(rows, at),
                None => window.core.retract(begin),
            }
        }
        let texts: Vec<String> = (window.core.body.iter()).map(Row::text).collect();
        assert_eq!(texts.first().map(String::as_str), Some("q0"));
        assert!(
            texts.iter().any(|text| text == "q59"),
            "the newest row stays"
        );
        // The rows the log gave while the session ran are bounded by the
        // budget, the newest kept: the oldest leave first.
        for n in 0..200 {
            window
                .core
                .row(Line::raw(line::Style::Plain, format!("row {n} {:60}", "")));
        }
        let held: Vec<String> = (window.core.body.iter()).map(Row::text).collect();
        let kept: usize = held.iter().map(String::len).sum();
        assert!(kept <= 4096 + 61, "the view held {kept} bytes");
        assert!(
            held.iter().any(|row| row.starts_with("row 199 ")),
            "the newest row left"
        );
        // Rows that leave say so, once, in a note above what is left.
        assert!(!held.iter().any(|row| row.ends_with("left this view")));
        let note = window.core.earlier().expect("a note says rows left").text();
        assert!(note.ends_with("earlier rows left this view"), "{note}");
    }
}
