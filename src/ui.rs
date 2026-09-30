//! The inline terminal UI. Finished lines go to the terminal's own scrollback;
//! only the prompt, running calls, and the status line are redrawn.
mod editor;
mod state;

use crate::{
    cancel::{self, Flag},
    config::{Config, Effort, Paths},
    error::{Error, Result},
    policy::Approval,
    session,
    turn::{self, ApprovalRequest, Event as TurnEvent, Outcome, Sink},
};
use crossterm::{
    cursor::{Hide, MoveRight, MoveUp, SetCursorStyle, Show},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    style::{Attribute, Print, SetAttribute},
    terminal::{self, Clear, ClearType},
};
use state::{Action, Command, Line, Meta, Mode, State, Style, Update};
use std::{
    io::{self, IsTerminal, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::ExitStatus,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Resumable sessions listed by `:sessions`. Older ones are counted, not read.
const SESSION_LIMIT: usize = 64;
/// An approval key counts only after this long without other input, so
/// typing that was meant for the prompt cannot answer.
const GUARD: Duration = Duration::from_millis(400);

pub fn require_terminal() -> Result<()> {
    if !io::stdin().is_terminal()
        || !io::stdout().is_terminal()
        || std::env::var("TERM").as_deref() == Ok("dumb")
    {
        return Err(Error::new("TuiRequiresTerminal"));
    }
    Ok(())
}

/// Raw mode and bracketed paste, restored on drop. `cursor` is the cursor's
/// row in the live area, which the next redraw erases.
struct Terminal {
    cursor: usize,
}
impl Terminal {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        let guard = Self { cursor: 0 };
        execute!(io::stdout(), EnableBracketedPaste)?;
        Ok(guard)
    }
    fn erase(&mut self, frame: &mut Vec<u8>) -> Result<()> {
        queue!(frame, Hide, Print('\r'))?;
        if self.cursor > 0 {
            queue!(frame, MoveUp(self.cursor as u16))?;
        }
        queue!(frame, Clear(ClearType::FromCursorDown))?;
        self.cursor = 0;
        Ok(())
    }
    fn draw(&mut self, state: &mut State) -> Result<()> {
        let (width, height) = terminal::size()?;
        // A pathological reported size cannot amplify the frame.
        state.width = usize::from(width.clamp(1, 1000));
        let height = usize::from(height.clamp(2, 500));
        let lines = state.take();
        let (live, row, column) = state.live(height - 1);
        let mut frame = Vec::new();
        self.erase(&mut frame)?;
        for line in &lines {
            print(&mut frame, line)?;
            queue!(frame, Print("\r\n"))?;
        }
        for (index, line) in live.iter().enumerate() {
            if index > 0 {
                queue!(frame, Print("\r\n"))?;
            }
            print(&mut frame, line)?;
        }
        let up = live.len() - 1 - row;
        if up > 0 {
            queue!(frame, MoveUp(up as u16))?;
        }
        queue!(frame, Print('\r'))?;
        if column > 0 {
            queue!(frame, MoveRight(column as u16))?;
        }
        let block = state.mode == Mode::Normal && state.command.is_none() && !state.asking;
        queue!(
            frame,
            if block {
                SetCursorStyle::SteadyBlock
            } else {
                SetCursorStyle::SteadyBar
            },
            Show
        )?;
        self.cursor = row;
        let mut out = io::stdout();
        out.write_all(&frame)?;
        out.flush()?;
        Ok(())
    }
    /// Erase the live area and print what is left to print.
    fn close(&mut self, state: &mut State) -> Result<()> {
        let mut frame = Vec::new();
        self.erase(&mut frame)?;
        for line in state.take() {
            print(&mut frame, &line)?;
            queue!(frame, Print("\r\n"))?;
        }
        queue!(frame, Show)?;
        let mut out = io::stdout();
        out.write_all(&frame)?;
        out.flush()?;
        Ok(())
    }
    /// Hand the terminal to `program FILE` and take it back. The outer error
    /// is the terminal's; the inner one is the program's.
    fn lend(
        &mut self,
        state: &mut State,
        program: &str,
        path: &Path,
    ) -> Result<io::Result<ExitStatus>> {
        self.close(state)?;
        execute!(
            io::stdout(),
            DisableBracketedPaste,
            SetCursorStyle::DefaultUserShape
        )?;
        terminal::disable_raw_mode()?;
        let status = cancel::Lent::install().map(|_lent| {
            // The variable is shell text, as with git: `code --wait` works.
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("{program} \"$1\""))
                .arg("sh")
                .arg(path)
                .status()
        });
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), EnableBracketedPaste)?;
        status
    }
}
fn restore() {
    let _ = execute!(
        io::stdout(),
        SetAttribute(Attribute::Reset),
        DisableBracketedPaste,
        SetCursorStyle::DefaultUserShape,
        Show
    );
    let _ = terminal::disable_raw_mode();
}
impl Drop for Terminal {
    fn drop(&mut self) {
        restore();
    }
}
fn print(frame: &mut Vec<u8>, line: &Line) -> Result<()> {
    match line.style {
        Style::Plain => {}
        Style::Bold => queue!(frame, SetAttribute(Attribute::Bold))?,
        Style::Dim => queue!(frame, SetAttribute(Attribute::Dim))?,
    }
    queue!(frame, Print(&line.text), SetAttribute(Attribute::Reset))?;
    if !line.note.is_empty() {
        queue!(
            frame,
            SetAttribute(Attribute::Dim),
            Print("  "),
            Print(&line.note),
            SetAttribute(Attribute::Reset)
        )?;
    }
    Ok(())
}
/// The first set variable, else `default`.
fn program(names: &[&str], default: &str) -> String {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| default.into())
}

enum Message {
    Update(Update),
    Approval(ApprovalRequest, SyncSender<Approval>),
    Finished(Result<Outcome>),
}
struct Worker {
    started: Instant,
    receiver: Option<Receiver<Message>>,
    cancel: Arc<Flag>,
    thread: Option<JoinHandle<()>>,
}
impl Worker {
    fn start(cfg: Config, path: PathBuf, prompt: String) -> Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(8);
        let flag = Arc::new(Flag::new(false));
        let cancel = flag.clone();
        let thread = thread::Builder::new().name("turn".into()).spawn(move || {
            let result = turn::run(
                &cfg,
                &prompt,
                &path,
                &mut Sink {
                    emit: &mut |event| match owned(event) {
                        Some(update) => post(&sender, Message::Update(update), &flag),
                        None => Ok(()),
                    },
                    approve: Some(&mut |request| await_approval(&sender, request, &flag)),
                },
                &flag,
            );
            // Completion does not depend on the flag. Dropping the receiver
            // releases a blocked sender before the worker is joined.
            let _ = sender.send(Message::Finished(result));
        })?;
        Ok(Self {
            started: Instant::now(),
            receiver: Some(receiver),
            cancel,
            thread: Some(thread),
        })
    }
    fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    fn join(&mut self) -> Result<()> {
        self.receiver.take();
        self.thread
            .take()
            .unwrap()
            .join()
            .map_err(|_| Error::new("WorkerFailed"))
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
        self.receiver.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
fn owned(event: &TurnEvent) -> Option<Update> {
    Some(match event {
        TurnEvent::Started { .. } => Update::Started,
        TurnEvent::Text { content } => Update::Text((*content).into()),
        TurnEvent::Reasoning { content } => Update::Reasoning((*content).into()),
        TurnEvent::Attempt {
            error,
            retry_ms: Some(_),
            ..
        } => Update::Retry(error.unwrap_or("retry")),
        TurnEvent::Assistant { message, usage } => Update::Assistant((*message).clone(), *usage),
        TurnEvent::Tool { message } => Update::Tool((*message).clone()),
        TurnEvent::Warning { content } => Update::Warning((*content).into()),
        _ => return None,
    })
}
fn post(sender: &SyncSender<Message>, mut message: Message, flag: &Flag) -> Result<()> {
    loop {
        match sender.try_send(message) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(_)) => return Err(Error::new("OutputFailed")),
            Err(TrySendError::Full(value)) => message = value,
        }
        cancel::sleep(flag, Duration::from_millis(5))?;
    }
}
fn await_approval(
    sender: &SyncSender<Message>,
    request: &ApprovalRequest,
    flag: &Flag,
) -> Result<Approval> {
    cancel::check(flag)?;
    // A fresh, single-use reply channel binds this answer to this request.
    // Closing it, closing the UI, or cancellation never implies permission.
    let (reply, receiver) = mpsc::sync_channel(1);
    post(sender, Message::Approval(request.clone(), reply), flag)?;
    loop {
        cancel::check(flag)?;
        match receiver.recv_timeout(Duration::from_millis(33)) {
            Ok(choice) => {
                cancel::check(flag)?;
                return Ok(choice);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(Error::new("Canceled")),
        }
    }
}

struct Asking {
    reply: SyncSender<Approval>,
    ready: Instant,
}

fn meta(cfg: &Config) -> Meta {
    let mut head = vec![cfg.profile.clone()];
    if cfg.model != cfg.profile {
        head.push(cfg.model.clone());
    }
    if let Some(effort) = cfg.reasoning_effort.filter(|e| *e != Effort::Default) {
        head.push(effort.label().into());
    }
    Meta {
        profiles: cfg.profiles.clone(),
        efforts: cfg.efforts().to_vec(),
        head: head.join(" · "),
        context_tokens: cfg.context_tokens,
        cost: cfg.cost,
        http: cfg.allow_http,
    }
}

fn fresh(sessions: &Path) -> Result<PathBuf> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(sessions)?;
    crate::private::Directory::open(sessions)?;
    Ok(sessions.join(crate::private::random()?))
}

struct Ui<'a> {
    cfg: Config,
    config_path: &'a Path,
    sessions: &'a Path,
    path: PathBuf,
    /// An explicit effort outlives a profile switch; otherwise each
    /// profile's default applies.
    effort: Option<Effort>,
    listing: Vec<session::Listing>,
    state: State,
    worker: Option<Worker>,
    asking: Option<Asking>,
}

pub fn run(
    mut cfg: Config,
    config_path: &Path,
    paths: &Paths,
    selected: Option<&Path>,
    effort: Option<Effort>,
) -> Result<()> {
    require_terminal()?;
    if let Some(effort) = effort {
        cfg.set_effort(effort)?;
    }
    let path = match selected {
        Some(path) => crate::config::resolve(&std::env::current_dir()?, path)?,
        None => fresh(&paths.sessions)?,
    };
    let existing = match std::fs::symlink_metadata(&path) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    // A resumed session supplies its working directory; configuration seeds a
    // new one. The other identity fields must still match at load.
    if existing {
        cfg.cwd = session::header(&path)?.cwd;
        if !cfg.cwd.is_dir() {
            return Err(Error::new("InvalidDirectory"));
        }
    }
    let header = turn::header(&cfg)?;
    // Validate policy before raw mode, even before the first prompt.
    let policy = cfg.policy.as_ref().ok_or(Error::new("MissingPolicy"))?;
    crate::policy::Policy::new(&crate::config::read(policy, 1024 * 1024)?)?;
    let mut state = State::new(meta(&cfg));
    if existing {
        let history = session::history(&path, &header, &cancel::CANCELLED)?;
        state.replay(&history.messages, history.usage);
    } else {
        state.note("enter sends · esc normal mode · :help");
    }
    state.note(&format!("session {}", path.display()));
    let mut ui = Ui {
        cfg,
        config_path,
        sessions: &paths.sessions,
        path,
        effort,
        listing: Vec::new(),
        state,
        worker: None,
        asking: None,
    };
    // Restore before the ordinary panic reporter prints. The hook is
    // process-wide; this executable owns its UI.
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {
        restore();
        eprintln!("harness: InternalFailure");
    }));
    let result = (|| {
        let mut term = Terminal::enter()?;
        let result = ui.interact(&mut term);
        ui.worker = None;
        term.close(&mut ui.state)?;
        result
    })();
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
/// Quote a word for a POSIX shell unless it is plainly safe.
fn quote(word: &str) -> String {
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
        let mut words = vec!["harness".to_owned()];
        let mut flag = |name: &str, value: &str| words.push(format!("--{name} {}", quote(value)));
        if self.config_path != default_config {
            flag("config", &self.config_path.to_string_lossy());
        }
        if self.cfg.profiles.len() > 1 {
            flag("profile", &self.cfg.profile);
        }
        let configured = Config::load(self.config_path, Some(&self.cfg.profile), None);
        if !configured.is_ok_and(|c| c.model == self.cfg.model) {
            flag("model", &self.cfg.model);
        }
        match self.path.strip_prefix(self.sessions) {
            Ok(id) if id.components().count() == 1 => flag("session-id", &id.to_string_lossy()),
            _ => flag("session", &self.path.to_string_lossy()),
        }
        words.join(" ")
    }
    fn interact(&mut self, term: &mut Terminal) -> Result<()> {
        let mut dirty = true;
        loop {
            cancel::check(&cancel::CANCELLED)?;
            dirty |= self.drain()?;
            if dirty {
                term.draw(&mut self.state)?;
                dirty = false;
            }
            let wait = if self.worker.is_some() { 16 } else { 100 };
            if !event::poll(Duration::from_millis(wait))? {
                continue;
            }
            dirty = true;
            let input = event::read()?;
            if self.asking.is_some() {
                if self.answer(input)? {
                    return Ok(());
                }
                continue;
            }
            match input {
                Event::Paste(text) => self.state.paste(&text),
                Event::Key(key) if key.kind != KeyEventKind::Release => match self.state.key(key) {
                    Action::None => {}
                    Action::Send(text) => {
                        self.state.user(&text);
                        let worker = Worker::start(self.cfg.clone(), self.path.clone(), text)?;
                        self.worker = Some(worker);
                        self.state.activity = Some("working");
                    }
                    Action::Run(command) => {
                        if self.run(command, term)? {
                            return Ok(());
                        }
                    }
                    Action::Edit => self.edit(term)?,
                    Action::Cancel => self.cancel(),
                    Action::Quit => return Ok(()),
                },
                _ => {}
            }
        }
    }
    fn cancel(&mut self) {
        if let Some(worker) = &self.worker {
            worker.stop();
            self.state.activity = Some("canceling");
        }
        // Dropping the reply channel refuses the pending call.
        self.asking = None;
        self.state.asking = false;
    }
    /// Apply what the turn reported. True if anything changed.
    fn drain(&mut self) -> Result<bool> {
        let Some(active) = &mut self.worker else {
            return Ok(false);
        };
        let mut changed = false;
        for _ in 0..64 {
            match active.receiver.as_ref().unwrap().try_recv() {
                Ok(Message::Update(update)) => self.state.update(update),
                Ok(Message::Approval(request, reply)) => {
                    if active.cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    if self.asking.is_some() {
                        return Err(Error::new("InvalidApproval"));
                    }
                    // Input queued before the question is not an answer to
                    // it. Bound draining; never drain forever.
                    for _ in 0..64 {
                        if !event::poll(Duration::ZERO)? {
                            break;
                        }
                        if let Event::Key(key) = event::read()?
                            && (key.code == KeyCode::Esc
                                || (key.code == KeyCode::Char('c')
                                    && key.modifiers.contains(KeyModifiers::CONTROL)))
                        {
                            active.stop();
                        }
                    }
                    if event::poll(Duration::ZERO)? {
                        active.stop();
                        self.state.message = "input flood before approval".into();
                    }
                    if active.cancel.load(Ordering::Relaxed) {
                        self.state.activity = Some("canceling");
                        continue;
                    }
                    self.state.ask(&request);
                    self.asking = Some(Asking {
                        reply,
                        ready: Instant::now() + GUARD,
                    });
                }
                Ok(Message::Finished(result)) => {
                    self.asking = None;
                    active.join()?;
                    let elapsed = active.started.elapsed();
                    self.worker = None;
                    self.state.finished(&result, elapsed);
                    return Ok(true);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    active.join()?;
                    return Err(Error::new("WorkerFailed"));
                }
            }
            changed = true;
        }
        Ok(changed)
    }
    /// Handle input while a call awaits approval. True to exit.
    fn answer(&mut self, input: Event) -> Result<bool> {
        let asking = self.asking.as_mut().unwrap();
        let now = Instant::now();
        let choice = match input {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                let plain = !control && !key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Char('d') if control => return Ok(true),
                    KeyCode::Char('c') if control => None,
                    KeyCode::Esc => None,
                    _ if now < asking.ready => {
                        asking.ready = now + GUARD;
                        return Ok(false);
                    }
                    KeyCode::Char('y') if plain => Some(Approval::AllowOnce),
                    KeyCode::Char('n') if plain => Some(Approval::Deny),
                    _ => {
                        asking.ready = now + GUARD;
                        return Ok(false);
                    }
                }
            }
            // Pasted data is never a decision.
            Event::Paste(_) => {
                asking.ready = now + GUARD;
                return Ok(false);
            }
            _ => return Ok(false),
        };
        let Some(choice) = choice else {
            self.cancel();
            return Ok(false);
        };
        let asking = self.asking.take().unwrap();
        asking
            .reply
            .try_send(choice)
            .map_err(|_| Error::new("ApprovalClosed"))?;
        self.state.answered(choice == Approval::AllowOnce);
        Ok(false)
    }

    /// Run a `:` command. True to exit. Failures show in the status line.
    fn run(&mut self, command: Command, term: &mut Terminal) -> Result<bool> {
        let changes_session = matches!(
            command,
            Command::New | Command::Profile(Some(_)) | Command::Resume(_) | Command::Rewind(_)
        );
        if self.worker.is_some() && changes_session {
            self.state.message = "Busy".into();
            return Ok(false);
        }
        let result = match command {
            Command::Quit => return Ok(true),
            Command::Help => {
                self.state.note(state::HELP);
                Ok(())
            }
            Command::Reasoning(shown) => {
                self.state.reasoning = shown;
                Ok(())
            }
            Command::New => fresh(self.sessions).map(|path| {
                self.path = path;
                self.state.usage = Default::default();
                self.state.last_artifact = None;
                self.state
                    .note(&format!("new session {}", self.path.display()));
            }),
            Command::Profile(None) => {
                // Hand-added profiles appear without a restart.
                if let Ok(fresh) = Config::load(self.config_path, Some(&self.cfg.profile), None) {
                    self.cfg.profiles = fresh.profiles;
                }
                for name in &self.cfg.profiles {
                    let mark = if *name == self.cfg.profile { '*' } else { ' ' };
                    self.state.note(&format!("{mark} {name}"));
                }
                Ok(())
            }
            Command::Profile(Some(name)) => self.switch(&name),
            Command::Effort(None) => {
                let current = self.cfg.reasoning_effort.unwrap_or(Effort::Default);
                for effort in self.cfg.efforts() {
                    let mark = if *effort == current { '*' } else { ' ' };
                    self.state.note(&format!("{mark} {}", effort.label()));
                }
                Ok(())
            }
            Command::Effort(Some(value)) => Effort::parse(&value)
                .ok_or(Error::new("InvalidEffort"))
                .and_then(|effort| {
                    self.cfg.set_effort(effort)?;
                    self.effort = Some(effort);
                    Ok(())
                }),
            Command::Sessions => self.sessions(),
            Command::Resume(number) => self.resume(number),
            Command::Rewind(count) => turn::header(&self.cfg).and_then(|header| {
                let (prompt, history) =
                    session::rewind(&self.path, &header, count, &cancel::CANCELLED)?;
                self.state.rewound(count, prompt, history.usage);
                Ok(())
            }),
            Command::Out(number) => match number.or(self.state.last_artifact) {
                None => Err(Error::new("NoOutput")),
                Some(number) => {
                    let path = self.path.join(format!("tool-{number}.bin"));
                    if !path.is_file() {
                        Err(Error::new("NoOutput"))
                    } else {
                        let pager = program(&["PAGER"], "less");
                        match term.lend(&mut self.state, &pager, &path)? {
                            Ok(status) if status.success() => Ok(()),
                            Ok(_) => Err(Error::new("PagerFailed")),
                            Err(error) => Err(error.into()),
                        }
                    }
                }
            },
        };
        if let Err(error) = result {
            self.state.message = error.name().into();
        }
        self.state.meta = meta(&self.cfg);
        Ok(false)
    }
    /// Re-read the configuration and adopt another profile. The working
    /// directory stays with the session; a change of endpoint, model, wire,
    /// instructions, or shell starts a new one.
    fn switch(&mut self, name: &str) -> Result<()> {
        let mut next = Config::load(self.config_path, Some(name), None)?;
        next.cwd = self.cfg.cwd.clone();
        if !next.cwd.is_dir() {
            return Err(Error::new("InvalidDirectory"));
        }
        let same = turn::header(&self.cfg)?.matches(&turn::header(&next)?);
        let path = if same {
            None
        } else {
            Some(fresh(self.sessions)?)
        };
        self.cfg = next;
        if let Some(effort) = self.effort {
            if self.cfg.efforts().contains(&effort) {
                self.cfg.reasoning_effort = Some(effort);
            } else {
                self.state.note(&format!(
                    "effort {} not offered by {}",
                    effort.label(),
                    self.cfg.profile
                ));
            }
        }
        match path {
            None => self.state.note(&format!("profile {}", self.cfg.profile)),
            Some(path) => {
                self.path = path;
                self.state.usage = Default::default();
                self.state.last_artifact = None;
                self.state.note(&format!(
                    "profile {} · new session {}",
                    self.cfg.profile,
                    self.path.display()
                ));
            }
        }
        Ok(())
    }
    fn sessions(&mut self) -> Result<()> {
        let inventory = match session::inventory(self.sessions, SESSION_LIMIT) {
            Err(error) if error.name() == "FileNotFound" => return Err(Error::new("NoSessions")),
            result => result?,
        };
        if inventory.entries.is_empty() {
            return Err(Error::new("NoSessions"));
        }
        for (index, entry) in inventory.entries.iter().enumerate() {
            let mark = if entry.path == self.path { '*' } else { ' ' };
            self.state.note(&format!(
                "{mark}{:>2}  {}  {}  {}",
                index + 1,
                entry.cwd.display(),
                entry.model,
                entry.id
            ));
        }
        if inventory.hidden + inventory.unavailable > 0 {
            self.state.note(&format!(
                "{} older not shown · {} unavailable",
                inventory.hidden, inventory.unavailable
            ));
        }
        self.listing = inventory.entries;
        Ok(())
    }
    /// Adopt a listed session: its recorded working directory and validated
    /// history. Nothing is written until the next turn.
    fn resume(&mut self, number: usize) -> Result<()> {
        let listing = number
            .checked_sub(1)
            .and_then(|index| self.listing.get(index))
            .ok_or(Error::new("UnknownSession"))?;
        let mut candidate = self.cfg.clone();
        candidate.cwd = listing.cwd.clone();
        if !candidate.cwd.is_dir() {
            return Err(Error::new("InvalidDirectory"));
        }
        let header = turn::header(&candidate)?;
        let history = session::history(&listing.path, &header, &cancel::CANCELLED)?;
        self.cfg = candidate;
        self.path = listing.path.clone();
        self.state.last_artifact = None;
        self.state.replay(&history.messages, history.usage);
        self.state.note(&format!("session {}", self.path.display()));
        Ok(())
    }
    /// Edit the prompt in `$VISUAL` or `$EDITOR` through a private file.
    fn edit(&mut self, term: &mut Terminal) -> Result<()> {
        let path = std::env::temp_dir().join(format!("harness-{}.md", crate::private::random()?));
        let result = self.edit_file(term, &path);
        let _ = std::fs::remove_file(&path);
        match result? {
            Ok(text) => self.state.edited(text),
            Err(error) => self.state.message = error.name().into(),
        }
        Ok(())
    }
    fn edit_file(&mut self, term: &mut Terminal, path: &Path) -> Result<Result<String>> {
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .and_then(|mut file| file.write_all(self.state.editor.text.as_bytes()));
        if let Err(error) = written {
            return Ok(Err(error.into()));
        }
        let editor = program(&["VISUAL", "EDITOR"], "vi");
        match term.lend(&mut self.state, &editor, path)? {
            Ok(status) if status.success() => {}
            Ok(_) => return Ok(Err(Error::new("EditorFailed"))),
            Err(error) => return Ok(Err(error.into())),
        }
        let read = || -> Result<String> {
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take(editor::INPUT_LIMIT as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > editor::INPUT_LIMIT {
                return Err(Error::new("InputLimit"));
            }
            String::from_utf8(bytes).map_err(|_| Error::new("InvalidUtf8"))
        };
        Ok(read())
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
}
