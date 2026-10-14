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
    config::{self, Config, Paths},
    error::{Error, Fact, Result, home},
    executor,
    file::{self, Directory},
    media::{self, Media},
    queue::Queue,
    session::{self, Entry, Record, Settings},
    turn::{self, Task},
    wire::Effort,
};
use command::Command;
use input::{Code, Input, Key};
use line::plural;
use state::{Action, Meta, State};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, mpsc::TryRecvError},
    time::Duration,
};
use terminal::{Temp, Terminal, program, restore};
use worker::{Message, Worker};

/// Resumable sessions listed by `:resume`. Older ones are counted, not read.
const SESSION_LIMIT: usize = 64;
/// Stops a running snippet.
const CTRL_C: Key = Key {
    control: true,
    ..Key::new(Code::Char('c'))
};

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
    /// The session's name. Like the directory, profile, and effort, it is
    /// a setting: recorded in the log, never sent.
    name: Option<String>,
    /// The settings the log holds last, so an unchanged one is not written.
    settled: Option<Settings>,
    path: PathBuf,
    listing: Vec<session::Listing>,
    state: State,
    worker: Option<Worker>,
    /// Prompts sent while a turn runs, shared with its thread.
    queue: Arc<Queue>,
    /// The first `open` is the startup line on stdout; later ones are notes.
    opened: bool,
    clock: Clock,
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
        Some(path) => crate::file::absolute(path)?,
        None => fresh(&paths.sessions)?,
    };
    let mut ui = Ui::new(cfg.clone(), config_path, &paths.sessions, clock);
    // Check the session and prompts before raw mode, even before the first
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
    let result = ui.terminal(prompt);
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

impl<'a> Ui<'a> {
    fn new(cfg: Config, config_path: &'a Path, sessions: &'a Path, clock: Clock) -> Self {
        Ui {
            cfg,
            config_path,
            sessions,
            name: None,
            settled: None,
            path: PathBuf::new(),
            listing: Vec::new(),
            state: State::new(Meta::default(), clock.clone()),
            worker: None,
            queue: Arc::new(Queue::default()),
            opened: false,
            clock,
        }
    }
    /// The command that reopens this session; it keeps its own profile and
    /// model.
    fn resume_command(&self, default_config: &Path) -> String {
        let mut words = vec!["lh".to_owned()];
        if self.config_path != default_config {
            let config = self.config_path.to_string_lossy();
            words.push(format!("--config {}", quote(&config)));
        }
        let session = match self.path.strip_prefix(self.sessions) {
            Ok(id) if id.components().count() == 1 => id.to_string_lossy(),
            _ => self.path.to_string_lossy(),
        };
        words.push(format!("--session {}", quote(&session)));
        words.join(" ")
    }
    fn terminal(&mut self, prompt: Option<String>) -> Result<()> {
        let mut term = Terminal::enter(self.cfg.file.colors)?;
        let sent = prompt.map_or(Ok(false), |text| self.act(Action::Send(text), &mut term));
        let result = sent.and_then(|_| self.interact(&mut term));
        self.worker = None;
        // A setting changed while a turn ran is kept on quit too.
        self.settle();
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
            let action = match input {
                _ if self.state.asking() => self.state.answer(&input, self.clock.now())?,
                Input::Paste(text) => {
                    self.state.paste(text.as_deref());
                    Action::None
                }
                Input::Key(key) => self.state.key(key),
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
                    self.state.send(&text);
                    self.start(Task::Prompt(text))?;
                }
            },
            Action::Run(command) => return Ok(self.run(command, term)),
            Action::Edit => self.edit(term),
            Action::Snippet(start, path, room) => {
                let text = snippet::text(&path, room, || self.output(&path, room, term));
                self.state.insert(start, text);
            }
            Action::Cancel => self.cancel(),
            Action::Quit => return Ok(true),
        }
        Ok(false)
    }
    /// What the executable snippet at `path` prints: run as a shell call is,
    /// in the working directory with the tools' environment and time limit.
    /// A turn goes on meanwhile; Ctrl-C stops the snippet.
    fn output(&mut self, path: &Path, limit: usize, term: &mut Terminal) -> Result<Vec<u8>> {
        let mut command = std::process::Command::new(path);
        command.current_dir(&self.cfg.cwd).env_clear();
        let paths = (self.path.as_path(), self.config_path);
        command.envs(turn::environment(std::env::vars_os(), paths, None));
        let timeout = Duration::from_secs(self.cfg.file.command_timeout_s.0.into());
        let (flag, clock) = (&cancel::Flag::new(false), self.clock.clone());
        self.state.message = "running the snippet; Ctrl-C stops it".into();
        term.draw(&mut self.state)?;
        std::thread::scope(|scope| {
            let bounds = (limit, timeout);
            let run = scope
                .spawn(move || executor::output(command, bounds, "SnippetFailed", flag, &clock));
            while !run.is_finished() {
                self.worker
                    .as_mut()
                    .map(|worker| worker.idle(&mut self.state));
                let key = term.keys.read(Duration::from_millis(16));
                let stop = key.map_or(true, |key| key == Some(Input::Key(CTRL_C)));
                if stop || cancel::check(&cancel::CANCELLED).is_err() {
                    flag.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            run.join().unwrap_or(Err(Error::new("SnippetFailed")))
        })
    }
    fn start(&mut self, task: Task) -> Result<()> {
        let worker = Worker::start(
            self.cfg.clone(),
            self.path.clone(),
            self.name.clone(),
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
            self.state.activity = Some("cancelling");
        }
        // Dropping the reply channel refuses the pending call.
        self.state.answered();
    }
    /// Apply what the turn reported. True if anything changed.
    fn drain(&mut self, term: &mut Terminal) -> Result<bool> {
        let Some(active) = &mut self.worker else {
            return Ok(false);
        };
        let mut changed = false;
        for _ in 0..64 {
            match active.next() {
                Ok(Message::Event(event)) => {
                    if let turn::Event::Record(Record::Started { settings, .. }) = &event {
                        self.settled = Some(settings.clone());
                    }
                    self.state.update(event)
                }
                Ok(Message::Approval(request, reply)) => {
                    if active.stopped() {
                        continue;
                    }
                    if self.state.asking() {
                        return Err(Error::new("InvalidApproval"));
                    }
                    if active.discard_input(&mut term.keys)? {
                        self.state.message = "input flood before approval".into();
                    }
                    if active.stopped() {
                        self.state.activity = Some("cancelling");
                        continue;
                    }
                    self.state.ask(&request, reply, self.clock.now());
                }
                Ok(Message::Finished(result)) => {
                    self.worker = None;
                    self.state.finished(&result);
                    // A turn that ended before taking them gives the prompts
                    // back, so nothing typed is lost.
                    self.state.returned(self.queue.take());
                    // A setting changed while the turn ran goes in now.
                    self.settle();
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
        self.settle();
        self.state.note(&format!("effort {}", effort.label()));
        Ok(())
    }
    /// Name the session. It is a setting, so a rename changes no
    /// conversation. Before the session exists it waits for the first turn.
    fn set_name(&mut self, name: Option<&str>) -> Result<()> {
        if let Some(name) = name
            && !config::valid_name(name)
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
            cwd: self.cfg.cwd.clone(),
            profile: self.cfg.name.clone(),
            effort: self.cfg.effort,
        }
    }
    /// Record the settings in the log, if they changed. A running turn
    /// records them as it ends, and a session not created yet with its first
    /// turn. A log that cannot take them does not stop the command; the
    /// status line says why.
    fn settle(&mut self) {
        let settings = self.settings();
        if self.worker.is_some() || !self.path.exists() || self.settled.as_ref() == Some(&settings)
        {
            return;
        }
        let header = turn::header(&self.cfg);
        let flag = &cancel::CANCELLED;
        match header.and_then(|h| session::settle(&self.path, &h, settings.clone(), flag)) {
            Ok(()) => self.settled = Some(settings),
            Err(error) => self.state.fail(&error),
        }
    }
    /// Drop the last `count` prompts and what followed them: an edit, like
    /// one made with Esc. The first of them returns to the prompt.
    fn rewind(&mut self, count: usize) -> Result<()> {
        let nothing = || Error::new("NothingToRewind");
        let header = turn::header(&self.cfg)?;
        let history = match session::history(&self.path, &header, &cancel::CANCELLED) {
            Err(error) if error.name() == "FileNotFound" => return Err(nothing()),
            history => history?,
        };
        let messages = &history.messages;
        let (index, prompt) = (messages.iter().enumerate())
            .filter(|(_, m)| m.typed())
            .nth_back(count.checked_sub(1).ok_or_else(nothing)?)
            .ok_or_else(nothing)?;
        let prompt = prompt.content.clone().unwrap_or_default();
        let entries = (0..index).map(Entry::Keep).collect();
        session::edit(&self.path, &header, messages, entries, &cancel::CANCELLED)?;
        self.state.rewound(count, prompt);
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
        self.lend(term, &pager, &temp.0, "PagerFailed")
    }
    /// Re-read the configuration and adopt another profile. The working
    /// directory stays with the session; a change of endpoint, model, or wire
    /// starts a new one.
    fn switch(&mut self, name: &str) -> Result<()> {
        let mut next = Config::load(self.config_path, Some(name))?;
        next.cwd = self.cfg.cwd.clone();
        crate::file::directory(&next.cwd)?;
        let effort = self.cfg.effort;
        let dropped = effort.filter(|effort| !next.efforts().contains(effort));
        if let (Some(effort), None) = (effort, dropped) {
            next.set_effort(effort)?;
        }
        // Everything that can fail comes before anything changes.
        let talks = |cfg: &Config| {
            (
                cfg.profile.endpoint.clone(),
                cfg.profile.model.clone(),
                cfg.profile.wire,
            )
        };
        let opened = if talks(&self.cfg) == talks(&next) {
            // The session keeps its own instructions and shell.
            next.continues = self.cfg.continues.clone();
            None
        } else {
            // A name for the old session goes to the new one.
            Some(self.prepare(next.clone(), fresh(self.sessions)?, self.name.clone())?)
        };
        // The cause first: the switch, then the new session it needs.
        if let Some(effort) = dropped {
            let label = effort.label();
            self.state
                .note(&format!("effort {label} not offered by {}", next.name));
        }
        self.state.note(&format!("profile {}", next.name));
        match opened {
            Some(opened) => self.adopt(opened),
            None => self.cfg = next,
        }
        self.settle();
        Ok(())
    }
    /// Use the session at `path` with `cfg`, named `name` if given. A
    /// recorded session supplies its working directory and must match the
    /// rest; a missing one starts here. Nothing changes on failure.
    fn open(&mut self, cfg: Config, path: PathBuf, name: Option<String>) -> Result<()> {
        let opened = self.prepare(cfg, path, name)?;
        self.adopt(opened);
        self.settle();
        Ok(())
    }
    /// The checks and reads of `open`; nothing is written. The session keeps
    /// the header it opens with, so a later change to the config's
    /// instructions or shell does not break it.
    fn prepare(&self, mut cfg: Config, path: PathBuf, name: Option<String>) -> Result<Opened> {
        let existing = match std::fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        let header = turn::header(&cfg)?;
        let history = if existing {
            let history = session::history(&path, &header, &cancel::CANCELLED)?;
            cfg.cwd = history
                .cwd()
                .ok_or(Error::new("InvalidSession"))?
                .to_owned();
            let back = crate::file::directory(&cfg.cwd);
            back.map_err(|error| error.during("returning to the session's directory"))?;
            history
        } else {
            session::History::default()
        };
        cfg.continues = Some(header);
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
        let recorded = history.settings.as_ref();
        self.name = name.or_else(|| recorded?.name.clone());
        self.settled = history.settings.clone();
        self.state.meta = meta(&cfg, self.name.as_deref());
        self.state.replay(&history);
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
        if name
            .as_deref()
            .is_some_and(|name| !config::valid_name(name))
        {
            return Err(Error::new("InvalidName"));
        }
        // The same model; today's instructions and shell.
        let mut cfg = self.cfg.clone();
        cfg.continues = None;
        self.open(cfg, fresh(self.sessions)?, name)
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
        self.cfg.cwd = path;
        self.settle();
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
            // its model. A session never named shows `-`.
            let name = entry.settings.as_ref().and_then(|s| s.name.as_deref());
            let (name, date) = (name.unwrap_or("-"), line::date(entry.created_ms));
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
            .ok_or_else(|| {
                let listed = self.listing.len().to_string();
                Error::new("UnknownSession").with(Fact::Detail("listed", listed))
            })?;
        let path = listing.path.clone();
        let cfg = turn::resume(self.config_path, &path, None, false)?;
        let cfg = cfg.ok_or_else(|| Error::new("UnknownSession").path(&path))?;
        self.open(cfg, path, None)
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
                    if history.is_some() {
                        self.state.usage.last = None;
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
    /// Hand the terminal to `program FILE`. A running turn goes on: its
    /// events are taken as they come, until one needs the terminal.
    fn lend(
        &mut self,
        term: &mut Terminal,
        program: &str,
        path: &Path,
        failed: &'static str,
    ) -> Result<()> {
        let worker = &mut self.worker;
        term.lend(&mut self.state, program, path, failed, |state| {
            worker.as_mut().is_some_and(|worker| worker.idle(state))
        })
    }
    /// Edit `text` through a private file.
    fn edit_text(&mut self, term: &mut Terminal, text: &str, limit: usize) -> Result<String> {
        let file = Temp::new(text)?;
        let editor = program(&["VISUAL", "EDITOR"], "vi");
        self.lend(term, &editor, &file.0, "EditorFailed")?;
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

    // What commands and turns do to the session, without a terminal: keys go
    // through `State` and `act` as they do on screen.
    use super::*;
    use crate::test_support::{Captured, HANG, Peer, call, events, records, response, tempdir};
    use serde_json::{Value, json};
    use std::{fs, sync::mpsc, time::Instant};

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
    /// `url`, and a `sub` directory. Returns the config and sessions paths.
    fn setup(root: &Path, url: &str, snippets: &[PathBuf]) -> (PathBuf, PathBuf) {
        let endpoint = format!("{url}/model");
        let file = json!({
            "default": "fixture",
            "profiles": {
                "fixture": {"endpoint": endpoint, "model": "fixture", "reasoning_effort": "high",
                            "reasoning_efforts": ["default", "low", "high"]},
                "other": {"endpoint": endpoint, "model": "other"}
            },
            "allow_http": true, "cwd": root, "allow": ["pwd", "true"], "snippets": snippets
        });
        crate::test_support::write(&root.join("config.json"), file);
        fs::create_dir(root.join("sub")).unwrap();
        (root.join("config.json"), root.join("sessions"))
    }
    fn body(request: &Captured) -> String {
        String::from_utf8_lossy(&request.body).into_owned()
    }
    fn log(session: &Path) -> Vec<Value> {
        records(&session.join("conversation.jsonl"))
    }
    /// The settings a session's log holds last.
    fn settings(session: &Path) -> Value {
        let log = log(session).into_iter().rev();
        (log.filter_map(|r| match r["type"].as_str() {
            Some("settings") => Some(r),
            Some("started") => Some(r["settings"].clone()),
            _ => None,
        }))
        .next()
        .unwrap()
    }
    fn count(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }
    fn id8(session: &Path) -> String {
        short(&session.file_name().unwrap().to_string_lossy())
    }
    impl<'a> Ui<'a> {
        fn test(
            config: &'a Path,
            sessions: &'a Path,
            path: Option<&Path>,
            name: Option<&str>,
        ) -> Self {
            let cfg = Config::load(config, None).unwrap();
            let mut ui = Ui::new(cfg.clone(), config, sessions, Clock::test(None));
            ui.state.width = 1000;
            let path = path.map_or_else(|| fresh(sessions).unwrap(), Path::to_owned);
            ui.open(cfg, path, name.map(str::to_owned)).unwrap();
            ui
        }
        /// Type `line` and press Enter.
        fn key(&mut self, line: &str) {
            self.state.prompt.set(line.into());
            let action = self.state.key(Key::new(Code::Enter));
            assert!(!self.act(action, &mut terminal::tests::quiet()).unwrap());
        }
        /// `key`, then what it showed once the turn it started is over.
        fn enter(&mut self, line: &str) -> String {
            self.key(line);
            self.pump(|ui| ui.worker.is_none().then_some(()));
            self.shown()
        }
        /// The lines printed since last asked, and the status message.
        fn shown(&mut self) -> String {
            let lines = self.state.take().into_iter().map(|line| line.text() + "\n");
            lines.collect::<String>() + &std::mem::take(&mut self.state.message)
        }
        /// Take the turn's events until `done` says so.
        fn pump<T>(&mut self, mut done: impl FnMut(&mut Self) -> Option<T>) -> T {
            let deadline = Instant::now() + HANG;
            loop {
                self.drain(&mut terminal::tests::quiet()).unwrap();
                if let Some(value) = done(self) {
                    return value;
                }
                assert!(Instant::now() < deadline, "the turn never got there");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[test]
    fn settings_change_in_place_and_a_new_session_records_them_at_its_first_turn() {
        let tmp = tempdir();
        let peer = Peer::start(vec![calls("pwd"), text("a"), text("b"), text("c")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, &[]);
        let sub = tmp.path().join("sub");
        let mut ui = Ui::test(&config, &sessions, None, None);
        // Refused changes change nothing, and say why.
        let before = ui.settings();
        let gone = format!("path {}", home(&tmp.path().join("gone")));
        for (line, error) in [
            (":name .hidden", "InvalidName"),
            (":cd sub", "InvalidPath"),
            (":cd ./gone", "InvalidDirectory"),
            (":effort max", "InvalidEffort"),
        ] {
            let shown = ui.enter(line);
            assert!(shown.ends_with(error), "{line}: {shown}");
            assert_eq!(line.ends_with("gone"), shown.contains(&gone), "{shown}");
        }
        assert_eq!(ui.settings(), before);
        // Before the first turn they wait, unwritten.
        assert_eq!(ui.enter(":name parser"), "name parser\n");
        assert_eq!(ui.enter(":name .hidden"), "InvalidName");
        assert_eq!(ui.state.meta.name.as_deref(), Some("parser"));
        assert_eq!(ui.enter(":cd ./sub"), format!("cwd {}\n", home(&sub)));
        assert_eq!(ui.enter(":thinking"), "thinking shown\n");
        assert!(!ui.path.exists());
        ui.enter("run it");
        let path = ui.path.clone();
        let log = log(&path);
        assert!(log[0]["created_ms"].as_u64().unwrap() > 0);
        let policy = log.iter().find(|r| r["type"] == "policy").unwrap();
        assert_eq!(policy["cwd"], sub.to_str().unwrap());
        let expected = json!({"name":"parser","cwd":sub,"profile":"fixture","effort":null});
        assert_eq!(settings(&path), expected);
        // Effort: listed, changed in place, and back to the provider's own.
        assert_eq!(ui.enter(":effort"), "  default\n  low\n* high\n");
        assert_eq!(ui.enter(":effort low"), "effort low\n");
        assert_eq!(ui.state.meta.head, "fixture low");
        assert_eq!(settings(&path)["effort"], "low");
        ui.enter("two");
        ui.enter(":effort default");
        ui.enter("three");
        assert_eq!(ui.enter(":name"), "name cleared\n");
        assert_eq!(settings(&path)["name"], Value::Null);
        assert_eq!(count(&sessions), 1);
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
            // The name is a label and the directory a setting: neither is sent.
            let system = body["messages"][0]["content"].as_str().unwrap();
            assert!(!system.contains(sub.to_str().unwrap()), "{system}");
            assert!(!body.to_string().contains("parser"), "{body}");
        }
    }

    #[test]
    fn profiles_new_and_resume_choose_the_session_and_its_settings() {
        let tmp = tempdir();
        let cost = json!({"prompt_tokens":1000,"completion_tokens":100,"cost":0.0042});
        let peer = Peer::start(vec![reply("one", None, cost), text("two"), text("three")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, &[]);
        let (root, sub) = (home(tmp.path()), home(&tmp.path().join("sub")));
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        // A provider's cost wins over local rates.
        assert!(ui.state.status(200).text().contains("$0.0042"));
        let first = ui.path.clone();
        assert_eq!(ui.enter(":profile"), "* fixture\n  other\n");
        // Another model needs another session; the first stays.
        let shown = ui.enter(":profile other");
        assert_eq!(
            shown,
            format!("profile other\nnew session {} · {root}\n", ui.id())
        );
        ui.enter("two");
        let second = ui.path.clone();
        // `:new` starts in this directory, named once its first turn creates it.
        ui.enter(":cd ./sub");
        assert!(ui.enter(":new planning").starts_with("new session"));
        assert!(!ui.path.exists());
        ui.enter("three");
        let third = ui.path.clone();
        assert_eq!(settings(&third)["name"], "planning");
        assert_eq!(
            settings(&third)["cwd"],
            tmp.path().join("sub").to_str().unwrap()
        );
        // The list, newest first, reads no history.
        let date = line::date(crate::clock::TEST_START_MS);
        let (a, b, c) = (id8(&third), id8(&second), id8(&first));
        assert_eq!(
            ui.enter(":resume"),
            format!(
                "*  1  planning  {a}  {date}  {sub}  other\n   2  -  {b}  {date}  {sub}  other\n   3  -  {c}  {date}  {root}  fixture\n"
            )
        );
        assert_eq!(
            ui.enter(":resume 4"),
            "UnknownSession · listed 3\nUnknownSession"
        );
        // A name given to an unsaved session stays with it.
        ui.enter(":new");
        ui.enter(&format!(":cd {}", tmp.path().display()));
        ui.enter(":name stray");
        // Resuming brings back the recorded directory and name.
        assert!(
            ui.enter(":resume 2")
                .ends_with(&format!("session {b} · {sub}\n"))
        );
        assert_eq!(
            (ui.name.as_deref(), &ui.cfg.cwd),
            (None, &tmp.path().join("sub"))
        );
        assert!(ui.enter(":resume 1").contains("three"));
        assert_eq!(ui.name.as_deref(), Some("planning"));
        // The same profile again keeps the session.
        assert_eq!(ui.enter(":profile other"), "profile other\n");
        assert_eq!((&ui.path, count(&sessions)), (&third, 3));
        assert_eq!(settings(&second)["name"], Value::Null);
        // A name given as a session opens renames it, and the cost reads back.
        drop(ui);
        let reopened = Ui::test(&config, &sessions, Some(&first), Some("titled"));
        assert_eq!(settings(&first)["name"], "titled");
        assert!(reopened.state.status(200).text().contains("$0.0042"));
        assert_eq!(count(&sessions), 3);
        let requests = peer.finish();
        let models: Vec<_> = (requests.iter())
            .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap()["model"].clone())
            .collect();
        assert_eq!(models, ["fixture", "other", "other"]);
    }

    #[test]
    fn a_session_keeps_the_system_file_it_began_with() {
        let tmp = tempdir();
        let peer = Peer::start(vec![text("a"), text("b"), text("c")]);
        let (config, sessions) = setup(tmp.path(), &peer.url, &[]);
        let rules = tmp.path().join("rules.md");
        fs::write(&rules, "original rules").unwrap();
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["system"] = json!(rules);
        crate::test_support::write(&config, file);
        let mut ui = Ui::test(&config, &sessions, None, None);
        ui.enter("one");
        let first = ui.path.clone();
        // A turn, a name, and the same profile again all continue it.
        fs::write(&rules, "changed rules").unwrap();
        ui.enter("two");
        assert_eq!(ui.enter(":name kept"), "name kept\n");
        assert_eq!(ui.enter(":profile fixture"), "profile fixture\n");
        assert_eq!(ui.path, first);
        // A new session takes today's.
        ui.enter(":new");
        ui.enter("three");
        assert_ne!(ui.path, first);
        let requests = peer.finish();
        let rules: Vec<_> = (requests.iter())
            .map(|r| body(r).contains("original rules"))
            .collect();
        assert_eq!(rules, [true, true, false]);
        assert!(body(&requests[2]).contains("changed rules"));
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
            if gate.recv().is_ok() {
                let _ = std::io::Write::write_all(stream, &replies[n]);
            }
        });
        let (config, sessions) = setup(tmp.path(), &peer.url, &[]);
        let mut ui = Ui::test(&config, &sessions, None, None);
        let at = |ui: &mut Ui<'_>, n: usize| assert_eq!(ui.pump(|_| arrivals.try_recv().ok()), n);
        ui.key("first");
        at(&mut ui, 0);
        // Sent before a call: it goes in after the call, at the next request.
        ui.key("second");
        ui.key(":name during");
        assert!(ui.shown().ends_with("name during\n"));
        go.send(()).unwrap();
        at(&mut ui, 1);
        // Sent before the reply that would end the turn: the turn goes on.
        ui.key("third");
        go.send(()).unwrap();
        at(&mut ui, 2);
        ui.key("fourth");
        assert!(
            !ui.act(Action::Cancel, &mut terminal::tests::quiet())
                .unwrap()
        );
        ui.pump(|ui| ui.worker.is_none().then_some(()));
        assert!(ui.shown().contains("returned 1 queued prompt"));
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
        let compact = tmp.path().join("compact.md");
        fs::write(&compact, "Summarize for the fixture.\n").unwrap();
        let (config, sessions) = setup(tmp.path(), &peer.url, &[]);
        let mut file: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        file["compact"] = json!(compact);
        crate::test_support::write(&config, file);
        let mut ui = Ui::test(&config, &sessions, None, None);
        assert_eq!(ui.enter(":rewind"), "NothingToRewind");
        assert!(ui.enter(":compact").contains("NothingToCompact"));
        ui.enter("alpha");
        ui.enter("beta");
        // The last prompt and what followed go; the prompt holds it again.
        assert_eq!(
            ui.enter(":rewind"),
            "rewound 1 prompt; the model no longer sees them\n"
        );
        assert_eq!(ui.state.prompt.text, "beta");
        assert!(log(&ui.path).contains(&json!({"type":"edit","messages":[0,1,2]})));
        ui.enter("gamma");
        // Without text, `:compact` sends the config's `compact` file.
        assert!(
            ui.enter(":compact")
                .contains("compacted: 4 messages removed")
        );
        ui.enter("delta");
        assert!(ui.enter(":compact keep names").contains("compacted: "));
        ui.enter("epsilon");
        let requests: Vec<_> = peer.finish().iter().map(body).collect();
        assert!(requests[2].contains("alpha reply") && !requests[2].contains("beta"));
        assert!(requests[3].contains("Summarize for the fixture."));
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
}
