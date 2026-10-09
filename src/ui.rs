//! The inline terminal UI. Finished lines go to the terminal's own scrollback;
//! only the prompt, running calls, and the status line are redrawn.
mod command;
mod edit;
mod input;
mod line;
mod prompt;
mod snippet;
mod state;
mod terminal;
mod width;
mod worker;

pub use terminal::require_terminal;

use crate::{
    cancel,
    clock::Clock,
    config::{Config, Paths},
    error::{Error, Result, home},
    file::{self, Directory},
    last::Last,
    media::{self, Media},
    queue::Queue,
    session,
    turn::{self, Task},
    wire::Effort,
};
use command::Command;
use input::Input;
use line::plural;
use state::{Action, Meta, State};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, mpsc::TryRecvError},
    time::Duration,
};
use terminal::{Temp, Terminal, program, restore};
use worker::{Answer, Asking, Message, Worker};

/// Resumable sessions listed by `:resume`. Older ones are counted, not read.
const SESSION_LIMIT: usize = 64;

fn meta(cfg: &Config, name: Option<&str>) -> Meta {
    let mut head = vec![cfg.name.clone()];
    if let Some(effort) = cfg
        .profile
        .reasoning_effort
        .filter(|e| *e != Effort::Default)
    {
        head.push(effort.label().into());
    }
    Meta {
        profiles: cfg.profiles.clone(),
        efforts: cfg.efforts().to_vec(),
        name: name.map(str::to_owned),
        // One status part: spaces, not the ` · ` between parts.
        head: head.join(" "),
        context_tokens: cfg.profile.context_tokens.map(|n| n.0.into()),
        cost: cfg.profile.cost,
        http: cfg.file.allow_http,
        snippets: cfg.file.snippets.clone().unwrap_or_default(),
        cwd: cfg.cwd.clone(),
        home: std::env::var_os("HOME").map(PathBuf::from),
        described: cfg.file.command_descriptions,
    }
}

fn fresh(sessions: &Path) -> Result<PathBuf> {
    crate::file::create_dir(sessions)?;
    crate::file::Directory::open(sessions)?;
    Ok(sessions.join(crate::file::random()?))
}

/// A session checked and read, ready to become the current one.
struct Opened {
    cfg: Config,
    path: PathBuf,
    existing: bool,
    history: session::History,
    name: Option<String>,
}

struct Ui<'a> {
    cfg: Config,
    config_path: &'a Path,
    sessions: &'a Path,
    /// A name for a session that does not exist yet, written once a turn
    /// creates it.
    pending: Option<String>,
    /// The name shown now: the pending one, or the one the session carries.
    /// Held here, so no redraw re-reads the record beside the log.
    name: Option<String>,
    /// Where `:profile` and `:effort` record what the next start repeats.
    last_path: &'a Path,
    path: PathBuf,
    /// An explicit effort outlives a profile switch; otherwise each
    /// profile's default applies.
    effort: Option<Effort>,
    listing: Vec<session::Listing>,
    state: State,
    worker: Option<Worker>,
    /// Prompts sent while a turn runs, shared with its thread.
    queue: Arc<Queue>,
    /// The first `open` is the startup line on stdout; later ones are notes.
    opened: bool,
    clock: Clock,
}

/// `effort` is the one already applied to `cfg`, kept across profile switches;
/// `name` is the one given on the command line, to write as the session
/// opens (or as it is created, if it does not exist yet).
pub fn run(
    cfg: Config,
    config_path: &Path,
    paths: &Paths,
    selected: Option<&Path>,
    effort: Option<Effort>,
    name: Option<String>,
    clock: Clock,
) -> Result<()> {
    let path = match selected {
        Some(path) => crate::file::absolute(path)?,
        None => fresh(&paths.sessions)?,
    };
    let mut ui = Ui {
        cfg: cfg.clone(),
        config_path,
        sessions: &paths.sessions,
        pending: None,
        name: None,
        last_path: &paths.last,
        path: PathBuf::new(),
        effort,
        listing: Vec::new(),
        state: State::new(Meta::default(), clock.clone()),
        worker: None,
        queue: Arc::new(Queue::default()),
        opened: false,
        clock,
    };
    // Check the session and policy before raw mode, even before the first
    // prompt.
    ui.open(cfg, path, name)?;
    // Restore before the ordinary panic reporter prints. The hook is
    // process-wide; this executable owns its UI.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {
        restore();
        eprintln!("lh: InternalFailure");
    }));
    // The line that opens a session, on stdout before the UI takes the
    // screen, so the terminal's own scrollback keeps it: the program, its
    // version, and this session, in the UI's own colors.
    let banner = terminal::banner(&ui.cfg.file.colors, &ui.id());
    let mut out = io::stdout();
    out.write_all(banner.as_bytes())?;
    out.flush()?;
    let result = ui.terminal();
    std::panic::set_hook(previous_hook);
    // Nothing sent means nothing saved: name only a session that exists.
    let summary = if ui.path.exists() {
        let command = ui.resume_command(&paths.config);
        crate::output::text(&mut io::stdout(), &format!("Resume: {command}\n"))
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
    kinds: &[media::Kind],
    session: &Path,
) -> std::result::Result<Media, String> {
    if kinds.is_empty() {
        return Err("this profile takes no files: its `media` is empty".into());
    }
    let full = cwd.join(path);
    let bytes = file::read_bytes(&full, media::FILE_LIMIT);
    let bytes = bytes.map_err(|error| format!("{path}: {}", error.name()))?;
    let name = (full.file_name().and_then(|name| name.to_str())).filter(|name| media::name(name));
    let name = name.ok_or_else(|| format!("{path}: its name cannot be shown"))?;
    let mut media = media::detect(&bytes, kinds, path)?;
    media.name = Some(name.into());
    let stored = Directory::open(session).and_then(|dir| media.store(&dir, &bytes));
    stored.map_err(|error| format!("{path}: {} while storing it", error.name()))?;
    Ok(media)
}
/// A session id as notes and lists show it; the full one resumes it.
fn short(id: &str) -> String {
    id.chars().take(8).collect()
}
/// Quote a word for a POSIX shell unless it is plainly safe.
pub(crate) fn quote(word: &str) -> String {
    let plain = |ch: char| ch.is_ascii_alphanumeric() || "/._-+=:@,".contains(ch);
    if !word.is_empty() && word.chars().all(plain) {
        word.into()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

impl Ui<'_> {
    /// The command that reopens this session with the same profile and model.
    fn resume_command(&self, default_config: &Path) -> String {
        let mut words = vec!["lh".to_owned()];
        let mut flag = |name: &str, value: &str| words.push(format!("--{name} {}", quote(value)));
        if self.config_path != default_config {
            flag("config", &self.config_path.to_string_lossy());
        }
        if self.cfg.profiles.len() > 1 {
            flag("profile", &self.cfg.name);
        }
        let configured = Config::load(self.config_path, Some(&self.cfg.name));
        if !configured.is_ok_and(|c| c.profile.model == self.cfg.profile.model) {
            flag("model", &self.cfg.profile.model);
        }
        match self.path.strip_prefix(self.sessions) {
            Ok(id) if id.components().count() == 1 => flag("session-id", &id.to_string_lossy()),
            _ => flag("session", &self.path.to_string_lossy()),
        }
        words.join(" ")
    }
    fn terminal(&mut self) -> Result<()> {
        let mut term = Terminal::enter(self.cfg.file.colors)?;
        let result = self.interact(&mut term);
        self.worker = None;
        term.close(&mut self.state)?;
        result
    }
    fn interact(&mut self, term: &mut Terminal) -> Result<()> {
        let mut dirty = true;
        // The running turn's elapsed seconds, redrawn as they change.
        let mut tick = None;
        loop {
            cancel::check(&cancel::CANCELLED)?;
            dirty |= self.drain(term)?;
            dirty |= term.resized()?;
            let now = (self.state.since).map(|since| self.clock.since(since).as_secs());
            dirty |= std::mem::replace(&mut tick, now) != now;
            if dirty {
                term.draw(&mut self.state)?;
                dirty = false;
            }
            let wait = if self.worker.is_some() { 16 } else { 100 };
            let Some(input) = term.keys.read(Duration::from_millis(wait))? else {
                continue;
            };
            dirty = true;
            if self.worker.as_ref().is_some_and(|w| w.asking.is_some()) {
                if self.answer(input)? {
                    return Ok(());
                }
                continue;
            }
            match input {
                Input::Paste(text) => self.state.paste(text.as_deref()),
                Input::Key(key) => {
                    let action = self.state.key(key);
                    if self.act(action, term)? {
                        return Ok(());
                    }
                }
            }
        }
    }
    /// Do what a key asked for. True to exit.
    fn act(&mut self, action: Action, term: &mut Terminal) -> Result<bool> {
        match action {
            Action::None => {}
            Action::Send(text) => match &self.worker {
                // A turn holds the model and the session: the prompt waits
                // for its next pause instead of being refused.
                Some(_) => match self.queue.push(&text) {
                    Ok(()) => self.state.queued(&text),
                    Err(error) => {
                        self.state.fail(&error);
                        self.state.prompt.set(text);
                    }
                },
                None => {
                    self.state.user(&text);
                    self.start(Task::Prompt(text))?;
                }
            },
            Action::Run(command) => return Ok(self.run(command, term)),
            Action::Edit => self.edit(term),
            Action::Cancel => self.cancel(),
            Action::Quit => return Ok(true),
        }
        Ok(false)
    }
    fn start(&mut self, task: Task) -> Result<()> {
        let worker = Worker::start(
            self.cfg.clone(),
            self.path.clone(),
            task,
            Arc::clone(&self.queue),
            self.clock.clone(),
        )?;
        self.state.activity = Some("working");
        self.state.since = Some(worker.started);
        self.worker = Some(worker);
        Ok(())
    }
    fn cancel(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.stop();
            // Dropping the reply channel refuses the pending call.
            worker.asking = None;
            self.state.activity = Some("cancelling");
        }
        self.state.answered();
    }
    /// Apply what the turn reported. True if anything changed.
    fn drain(&mut self, term: &mut Terminal) -> Result<bool> {
        let Some(active) = &mut self.worker else {
            return Ok(false);
        };
        let mut changed = false;
        for _ in 0..64 {
            match active.receiver.as_ref().unwrap().try_recv() {
                Ok(Message::Event(event)) => self.state.update(event),
                Ok(Message::Approval(request, reply)) => {
                    if active.stopped() {
                        continue;
                    }
                    if active.asking.is_some() {
                        return Err(Error::new("InvalidApproval"));
                    }
                    if active.discard_input(&mut term.keys)? {
                        self.state.message = "input flood before approval".into();
                    }
                    if active.stopped() {
                        self.state.activity = Some("cancelling");
                        continue;
                    }
                    self.state.ask(&request);
                    active.asking = Some(Asking::new(reply, self.clock.now()));
                }
                Ok(Message::Finished(result)) => {
                    let elapsed = self.clock.since(active.started);
                    self.worker = None;
                    self.state.finished(&result, elapsed);
                    // A turn that ended before taking them gives the prompts
                    // back, so nothing typed is lost.
                    self.state.returned(self.queue.take());
                    // The first turn creates the session; a name given
                    // before it can be written now.
                    if self.path.exists() {
                        self.flush_pending();
                    }
                    return Ok(true);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    return Err(Error::new("WorkerFailed"));
                }
            }
            changed = true;
        }
        Ok(changed)
    }
    /// Handle input while a call awaits approval. True to exit.
    fn answer(&mut self, input: Input) -> Result<bool> {
        let worker = self.worker.as_mut().unwrap();
        let asking = worker.asking.as_mut().unwrap();
        let choice = match asking.answer(&input, self.clock.now()) {
            Answer::Choose(choice) => choice,
            Answer::Cancel => {
                self.cancel();
                return Ok(false);
            }
            Answer::Quit => return Ok(true),
            Answer::Wait => return Ok(false),
        };
        let asking = worker.asking.take().unwrap();
        asking
            .reply
            .try_send(choice)
            .map_err(|_| Error::new("ApprovalClosed"))?;
        self.state.answered();
        Ok(false)
    }

    /// Run a `:` command. True to exit. Failures show in the status line.
    fn run(&mut self, command: Command, term: &mut Terminal) -> bool {
        if command.name == "q" {
            return true;
        }
        if let Err(error) = self.command(command, term) {
            self.state.fail(&error);
        }
        self.state.meta = meta(&self.cfg, self.name.as_deref());
        term.colors = self.cfg.file.colors;
        false
    }
    fn command(&mut self, command: Command, term: &mut Terminal) -> Result<()> {
        let number = command.number();
        match (command.name, command.arg) {
            ("help", _) => self.state.note(command::HELP),
            ("thinking", _) => {
                self.state.reasoning ^= true;
                let shown = if self.state.reasoning {
                    "shown"
                } else {
                    "hidden"
                };
                self.state.note(&format!("thinking {shown}"));
            }
            ("profile", None) => self.profiles(),
            ("effort", None) => self.efforts(),
            ("effort", Some(value)) => self.set_effort(&value)?,
            ("resume", None) => self.sessions()?,
            ("tool", _) => self.page(number, term)?,
            ("name", arg) => self.set_name(arg.as_deref())?,
            // The rest change the session, which a turn holds.
            _ if self.worker.is_some() => return Err(Error::new("Busy")),
            ("new", name) => self.new_session(name)?,
            ("cd", Some(dir)) => self.change_dir(&dir)?,
            ("profile", Some(name)) => self.switch(&name)?,
            ("resume", Some(_)) => self.resume(number.unwrap_or(0))?,
            ("rewind", _) => self.rewind(number.unwrap_or(1))?,
            ("compact", text) => {
                // Like every command, not echoed: the turn shows its note.
                self.state.begin();
                self.start(Task::Compact(text))?;
            }
            (name, _) => unreachable!("{name} has no handler"),
        }
        Ok(())
    }
    fn profiles(&mut self) {
        // Hand-added profiles appear without a restart.
        if let Ok(fresh) = Config::load(self.config_path, Some(&self.cfg.name)) {
            self.cfg.profiles = fresh.profiles;
        }
        for name in &self.cfg.profiles {
            self.state.item(*name == self.cfg.name, name);
        }
    }
    fn efforts(&mut self) {
        let current = self.cfg.profile.reasoning_effort.unwrap_or(Effort::Default);
        for effort in self.cfg.efforts() {
            self.state.item(*effort == current, effort.label());
        }
    }
    fn set_effort(&mut self, value: &str) -> Result<()> {
        let effort = Effort::parse(value).ok_or(Error::new("InvalidEffort"))?;
        self.cfg.set_effort(effort)?;
        self.effort = Some(effort);
        self.remember();
        self.state.note(&format!("effort {}", effort.label()));
        Ok(())
    }
    /// Name the session: written beside the log, not in it, so a rename
    /// changes no conversation and a session from before has none. Before
    /// the session exists it waits for the first turn to create it.
    fn set_name(&mut self, name: Option<&str>) -> Result<()> {
        if let Some(name) = name {
            session::Meta::check_name(name)?;
        }
        match self.path.exists() {
            true => session::Meta::set_name(&self.path, name)?,
            // Nothing sent means nothing saved: the name waits for the
            // session, and the badge shows it already.
            false => self.pending = name.map(str::to_owned),
        }
        self.name = name.map(str::to_owned);
        self.state.meta.name = self.name.clone();
        let note = match name {
            Some(name) => format!("name {name}"),
            None => "name cleared".into(),
        };
        self.state.note(&note);
        Ok(())
    }
    /// Write the name given before the session existed, now that the first
    /// turn has created it. The date is already there; this adds the name.
    fn flush_pending(&mut self) {
        let Some(name) = self.pending.take() else {
            return;
        };
        if let Err(error) = session::Meta::set_name(&self.path, Some(&name)) {
            // The badge keeps showing it; the message says why it did not
            // reach the record.
            self.state.fail(&error);
        }
    }
    /// Record the profile and explicit effort for the next start. Best
    /// effort: a store that cannot be written does not stop the command.
    fn remember(&mut self) {
        let last = Last::new(Some(self.cfg.name.clone()), self.effort);
        let _ = last.save(self.last_path);
    }
    fn rewind(&mut self, count: usize) -> Result<()> {
        let header = turn::header(&self.cfg)?;
        let (prompt, history) = session::rewind(&self.path, &header, count, &cancel::CANCELLED)?;
        self.state.rewound(count, prompt, history.usage);
        Ok(())
    }
    /// Show a tool call's full record -- input, metadata, and output -- in the
    /// pager. The output itself is never printed to the chat.
    fn page(&mut self, number: Option<usize>, term: &mut Terminal) -> Result<()> {
        let number = number
            .or(self.state.last_tool)
            .ok_or(Error::new("NoOutput"))?;
        let output = self.path.join(session::artifact(number));
        if !output.is_file() {
            return Err(Error::new("NoOutput"));
        }
        let header = self.state.record(number).unwrap_or("").to_owned();
        let bytes = crate::file::read(&output, crate::conversation::OUTPUT_LIMIT)?;
        let temp = Temp::from_parts(&[header.as_bytes(), b"\n", &bytes])?;
        let pager = program(&["PAGER"], "less");
        term.lend(&mut self.state, &pager, &temp.0, "PagerFailed")
    }
    /// Re-read the configuration and adopt another profile. The working
    /// directory stays with the session; a change of endpoint, model, wire,
    /// instructions, or shell starts a new one.
    fn switch(&mut self, name: &str) -> Result<()> {
        let mut next = Config::load(self.config_path, Some(name))?;
        next.cwd = self.cfg.cwd.clone();
        crate::file::directory(&next.cwd)?;
        let dropped = self
            .effort
            .filter(|effort| !next.efforts().contains(effort));
        if let (Some(effort), None) = (self.effort, dropped) {
            next.profile.reasoning_effort = Some(effort);
        }
        // Everything that can fail comes before anything changes.
        let opened = if turn::header(&self.cfg)? == turn::header(&next)? {
            None
        } else {
            // A name waiting for the old session goes to the new one.
            Some(self.prepare(next.clone(), fresh(self.sessions)?, self.pending.clone())?)
        };
        // The cause first: the switch, then the new session it needs.
        if let Some(effort) = dropped {
            // The effort does not carry over, so it is no longer remembered
            // either.
            self.effort = None;
            let label = effort.label();
            self.state
                .note(&format!("effort {label} not offered by {}", next.name));
        }
        self.state.note(&format!("profile {}", next.name));
        match opened {
            Some(opened) => self.adopt(opened),
            None => self.cfg = next,
        }
        self.remember();
        Ok(())
    }
    /// Use the session at `path` with `cfg`, named `name` if given. A
    /// recorded session supplies its working directory and must match the
    /// rest; a missing one starts here. Nothing changes on failure.
    fn open(&mut self, cfg: Config, path: PathBuf, name: Option<String>) -> Result<()> {
        let opened = self.prepare(cfg, path, name)?;
        self.adopt(opened);
        Ok(())
    }
    /// The checks and reads of `open`. The one write: a name given for a
    /// session that exists renames it now; a missing session keeps the name
    /// until the first turn creates it, and shows it meanwhile.
    fn prepare(&self, mut cfg: Config, path: PathBuf, name: Option<String>) -> Result<Opened> {
        let existing = match std::fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        let history = if existing {
            cfg.cwd = session::cwd(&path)?;
            let back = crate::file::directory(&cfg.cwd);
            back.map_err(|error| error.during("returning to the session's directory"))?;
            session::history(&path, &turn::header(&cfg)?, &cancel::CANCELLED)?
        } else {
            turn::header(&cfg)?;
            session::History::default()
        };
        cfg.policy()?;
        if existing && let Some(name) = &name {
            session::Meta::set_name(&path, Some(name))?;
        }
        Ok(Opened {
            cfg,
            path,
            existing,
            history,
            name,
        })
    }
    fn adopt(&mut self, opened: Opened) {
        let Opened {
            cfg,
            path,
            existing,
            history,
            name,
        } = opened;
        self.pending = name.clone().filter(|_| !existing);
        self.name = name.or_else(|| session::Meta::load(&path).and_then(|meta| meta.name));
        self.state.meta = meta(&cfg, self.name.as_deref());
        self.state.replay(&history.messages, history.usage);
        // The first open already printed this on stdout as the startup
        // line; a later one is a note, since the UI owns the screen by then.
        if std::mem::replace(&mut self.opened, true) {
            let new = if existing { "" } else { "new " };
            let id = path.file_name().unwrap_or_default().to_string_lossy();
            let cwd = home(&cfg.cwd);
            self.state
                .note(&format!("{new}session {} · {cwd}", short(&id)));
        }
        (self.cfg, self.path) = (cfg, path);
    }
    /// This session's id, as the startup line and the notes show it.
    fn id(&self) -> String {
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        short(&name)
    }
    /// Start a session here, optionally named. Nothing is written yet, so
    /// the name waits for the first turn, like `:name` before one.
    fn new_session(&mut self, name: Option<String>) -> Result<()> {
        if let Some(name) = name.as_deref() {
            session::Meta::check_name(name)?;
        }
        self.open(self.cfg.clone(), fresh(self.sessions)?, name)
    }
    /// Change the working directory in place: later commands run here, and
    /// `$./` paths start here. The session's identity and history are
    /// unchanged, so the conversation goes on and the provider's cache still
    /// matches. The session keeps the directory beside its log, so a resume
    /// continues here; a new session starts where lh does. The path is parsed
    /// like a `$` path -- `/`, `~/`, or `./`, folded -- and must be an
    /// existing directory. The current directory itself is a quiet no-op.
    fn change_dir(&mut self, arg: &str) -> Result<()> {
        let path = snippet::path(arg, &self.state.meta)?.ok_or(Error::new("InvalidPath"))?;
        crate::file::directory(&path)?;
        if path == self.cfg.cwd {
            return Ok(());
        }
        // A session not created yet records the directory in its log's first
        // line instead.
        if self.path.exists() {
            session::Meta::set_cwd(&self.path, &path)?;
        }
        self.cfg.cwd = path;
        self.state.note(&format!("cwd {}", home(&self.cfg.cwd)));
        Ok(())
    }
    fn sessions(&mut self) -> Result<()> {
        let inventory = crate::file::missing(session::inventory(self.sessions, SESSION_LIMIT))?
            .ok_or(Error::new("NoSessions"))?;
        if inventory.entries.is_empty() {
            return Err(Error::new("NoSessions"));
        }
        for (index, entry) in inventory.entries.iter().enumerate() {
            // The name it was given, its id, the day it began, where, and
            // its model. A session from before its record existed has no
            // name (`-`) and no day (`?`).
            let name = entry.name.as_deref().unwrap_or("-");
            let date = entry.created_ms.map(line::date).unwrap_or("?".into());
            let text = format!(
                "{:>2}  {name}  {}  {date}  {}  {}",
                index + 1,
                short(&entry.id),
                home(&entry.cwd),
                entry.model
            );
            self.state.item(entry.path == self.path, &text);
        }
        let mut more = Vec::new();
        if inventory.hidden > 0 {
            let sessions = plural(inventory.hidden, "older session");
            more.push(format!("{sessions} not shown"));
        }
        if inventory.unavailable > 0 {
            more.push(format!("{} unreadable", inventory.unavailable));
        }
        if !more.is_empty() {
            self.state.note(&more.join(" · "));
        }
        self.listing = inventory.entries;
        Ok(())
    }
    fn resume(&mut self, number: usize) -> Result<()> {
        let listing = number
            .checked_sub(1)
            .and_then(|index| self.listing.get(index))
            .ok_or(Error::new("UnknownSession"))?;
        self.open(self.cfg.clone(), listing.path.clone(), None)
    }
    /// Edit the conversation and the prompt in `$VISUAL` or `$EDITOR`.
    /// During a turn, or before the first, only the prompt. Failures show in
    /// the status line.
    fn edit(&mut self, term: &mut Terminal) {
        let result = if self.worker.is_some() || !self.path.exists() {
            let text = self.state.prompt.text.clone();
            (self.edit_text(term, &text, prompt::INPUT_LIMIT)).map(|text| self.state.edited(text))
        } else {
            self.edit_conversation(term)
        };
        if let Err(error) = result {
            self.state.fail(&error);
        }
    }
    /// Reopens the text with the problem on top until it reads back. Text
    /// without blocks, or unchanged since the problem, is discarded.
    fn edit_conversation(&mut self, term: &mut Terminal) -> Result<()> {
        let header = turn::header(&self.cfg)?;
        let history = session::history(&self.path, &header, &cancel::CANCELLED)?;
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
            let (cwd, kinds) = (&self.cfg.cwd, &self.cfg.profile.media);
            let mut add = |path: &str| attach(path, cwd, kinds, &self.path);
            let parsed = edit::parse(&back, messages, header.wire, &mut add);
            let applied = parsed.and_then(|edit| match edit.entries.clone() {
                None => Ok((edit, None)),
                Some(entries) => {
                    session::edit(&self.path, &header, messages, entries, &cancel::CANCELLED)
                        .map(|history| (edit, Some(history)))
                        .map_err(|error| error.name().to_owned())
                }
            });
            match applied {
                Ok((edit, history)) => {
                    if let Some(history) = history {
                        self.state.usage = history.usage;
                        let counts = [
                            (edit.changed, "changed"),
                            (edit.added, "added"),
                            (edit.removed, "removed"),
                        ];
                        let counts: Vec<String> = (counts.iter())
                            .filter(|(count, _)| *count > 0)
                            .map(|(count, what)| format!("{count} {what}"))
                            .collect();
                        match counts.is_empty() {
                            true => self.state.note("edited"),
                            false => self.state.note(&format!("edited: {}", counts.join(", "))),
                        }
                    }
                    self.state.edited(edit.prompt);
                    return Ok(());
                }
                Err(error) => {
                    text = format!("error: {error}\n\n{body}");
                    previous = Some(body);
                }
            }
        }
    }
    /// Edit `text` through a private file.
    fn edit_text(&mut self, term: &mut Terminal, text: &str, limit: usize) -> Result<String> {
        let file = Temp::new(text)?;
        let editor = program(&["VISUAL", "EDITOR"], "vi");
        term.lend(&mut self.state, &editor, &file.0, "EditorFailed")?;
        // Validated as UTF-8 by the bounded read.
        Ok(String::from_utf8(crate::file::read(&file.0, limit)?).unwrap())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn resume_words_are_quoted_for_the_shell() {
        assert_eq!(super::quote("/tmp/s-1_a.b"), "/tmp/s-1_a.b");
        assert_eq!(super::quote("my dir/it's"), r"'my dir/it'\''s'");
        assert_eq!(super::quote(""), "''");
    }
    #[test]
    fn an_added_file_is_read_from_the_working_directory_and_stored() {
        use crate::media::{KINDS, Kind};
        use std::fs;
        let chunk = |kind: &[u8], data: &[u8]| {
            [&(data.len() as u32).to_be_bytes()[..], kind, data, &[0; 4]].concat()
        };
        let png = [
            &b"\x89PNG\r\n\x1a\n"[..],
            &chunk(b"IHDR", &[0, 0, 0, 2, 0, 0, 0, 1, 8, 2, 0, 0, 0]),
            &chunk(b"IDAT", b"x"),
            &chunk(b"IEND", b""),
        ]
        .concat();
        let tmp = crate::test_support::tempdir();
        let (cwd, session) = (tmp.path().join("work"), tmp.path().join("session"));
        for dir in [&cwd, &session] {
            crate::file::create_dir(dir).unwrap();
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
}
