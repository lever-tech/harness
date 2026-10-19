//! `lh serve`: one session over HTTP, for a browser on the same network.
//! A subcommand, not a daemon: one turn at a time, like the terminal UI, and
//! the same turn, log, and `:` grammar underneath. No TLS and no
//! authentication — the network is the boundary — and the address it binds is
//! the caller's to choose.
mod http;
mod hub;

use crate::{
    cancel::{self, Flag},
    clock::Clock,
    config::{self, Config},
    conversation::{self, AgentAction, PROMPT_LIMIT},
    error::{Error, Result},
    file, json,
    mcp::Servers,
    policy::Approval,
    queue::Queue,
    session::{self, Appended, Entry, Record, Settings},
    turn::{self, Event, Request as Call, Sink, Task},
    ui::command::{self, Command},
    wire::Effort,
};
use hub::{ASK, Finished, Hub};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    io::Write,
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

/// The port `serve` listens on without `--port`.
pub const PORT: u16 = 8790;
/// Sessions `GET /sessions` lists.
const SESSION_LIMIT: usize = 64;
/// Bytes of one artifact served; the rest is not shown.
const ARTIFACT_LIMIT: usize = 16 * 1024 * 1024;
/// The client: one file, no build step, served as it is.
const CLIENT: &str = include_str!("serve/client.html");

/// What one `:` command does here, and whether the client must read the
/// session again.
type Run = fn(&mut Serve, Option<String>) -> Result<bool>;
/// Every `:` command and what the web client does with it. The grammar is
/// `command::HELP`; this is the other half, and a test holds the two
/// together.
const COMMANDS: &[(&str, Run)] = &[
    ("new", new),
    ("name", name),
    ("profile", profile),
    ("effort", effort),
    ("session", session),
    ("rewind", rewind),
    ("compact", compact),
    ("help", help),
    ("q", quit),
];

/// Everything the routes share. One lock: a turn is one at a time, and what
/// it leaves behind is small.
pub struct Serve {
    cfg: Config,
    config_path: PathBuf,
    sessions: PathBuf,
    path: PathBuf,
    name: Option<String>,
    /// The settings this server last read or wrote, so it writes only what
    /// changed; another view's changes in the log stay.
    settled: Option<Settings>,
    /// Log bytes this server is current with: a turn never answers what the
    /// user did not see. Another view's records advance it only as a client
    /// reads them; a write of this server's own, as it makes it.
    seen: Option<u64>,
    /// The log, as far as this server has read it: what another view of the
    /// session appends is published from here.
    tail: Option<session::Tail>,
    /// The log could not be read. Noted once; reads go on each second.
    lost: bool,
    /// The events, and the calls waiting for an answer.
    hub: Arc<Hub>,
    /// How long a call waits for an answer; the tests shorten it.
    ask: Duration,
    busy: bool,
    queue: Arc<Queue>,
    servers: Arc<Servers>,
    clock: Clock,
}
impl Serve {
    /// The session at `session`, or a new one under `sessions`; `name` names
    /// it, else it keeps the one it was given.
    pub fn new(
        cfg: Config,
        config_path: &Path,
        sessions: &Path,
        session: Option<&Path>,
        name: Option<String>,
        clock: Clock,
    ) -> Result<Self> {
        let hub = Arc::new(Hub::new(clock.clone()));
        let mut server = Self {
            cfg,
            config_path: config_path.to_owned(),
            sessions: sessions.to_owned(),
            path: PathBuf::new(),
            name,
            settled: None,
            // A session with no log is followed from zero, as the terminal
            // UI follows one it just made: the guard stays on.
            seen: Some(0),
            tail: None,
            lost: false,
            hub,
            ask: ASK,
            busy: false,
            queue: Arc::new(Queue::default()),
            servers: Arc::new(Servers::new(clock.clone())),
            clock,
        };
        match session {
            Some(path) if path.exists() => {
                let (history, tail) = session::follow(path, &cancel::CANCELLED)?;
                let records: Vec<Record> = history.tail.iter().cloned().collect();
                server.name = server
                    .name
                    .or_else(|| history.settings.as_ref()?.name.clone());
                server.settled = history.settings.clone();
                server.seen = Some(tail.bytes());
                server.tail = Some(tail);
                server.path = path.to_owned();
                server.hub.seed(&records)?;
                if history.skipped > 0 {
                    let count = history.skipped;
                    server.note(&format!("{count} earlier messages are not shown"))?;
                }
            }
            Some(path) => {
                server.tail = Some(session::Tail::new(path, 0));
                server.path = path.to_owned();
            }
            None => {
                server.path = session::fresh(sessions)?;
                server.tail = Some(session::Tail::new(&server.path, 0));
            }
        }
        Ok(server)
    }
    /// Answer connections on `bind` until Ctrl-C.
    pub fn run(self, bind: SocketAddr) -> Result<()> {
        let listener = TcpListener::bind(bind)?;
        let _signals = cancel::Signals::install()?;
        writeln!(std::io::stderr(), "lh: http://{bind}/")?;
        self.listen(listener, &cancel::CANCELLED)
    }
    /// Answer connections on `listener` until `stop`: the signal handler's
    /// flag, or a test's own.
    fn listen(self, listener: TcpListener, stop: &std::sync::atomic::AtomicBool) -> Result<()> {
        let serve = Arc::new(Mutex::new(self));
        let answering = Arc::clone(&serve);
        let handle: Arc<http::Handler> = Arc::new(move |request, stream| {
            let _ = route(&answering, request, stream);
        });
        // Another view's records are published by the loop that answers
        // connections: one look a second, no thread and no timer of its own.
        let tick = move || {
            let mut serve = serve.lock().unwrap_or_else(|error| error.into_inner());
            // A turn that ended is taken first: its records are not read
            // again, and its `busy` is not what follows.
            serve.applied();
            serve.follow();
        };
        http::listen(listener, stop, handle, &tick)
    }
    /// The id of the session it serves.
    fn id(&self) -> String {
        session::id(&self.sessions, &self.path)
    }
    /// Say what a command did, where the client reads it.
    fn note(&self, content: &str) -> Result<()> {
        self.hub.push(&Event::Note {
            content: content.into(),
        })
    }
    /// Refuse what only a free session can do: one turn at a time.
    fn idle(&self) -> Result<()> {
        match self.busy {
            true => Err(Error::new("Busy")),
            false => Ok(()),
        }
    }
    /// This server wrote `range` of the log: it has seen it, and following
    /// goes on from there.
    fn wrote(&mut self, range: std::ops::Range<u64>) {
        self.seen = Some(range.end);
        if let Some(tail) = &mut self.tail {
            tail.wrote(range);
        }
    }
    /// Show what another view of the session appended to the log, and take
    /// the settings it recorded. A turn of this server's own holds the log,
    /// so nothing else appends while it runs.
    fn follow(&mut self) {
        if self.busy {
            return;
        }
        let Some(tail) = &mut self.tail else {
            return;
        };
        let appended = match tail.read() {
            Ok(Some(appended)) => appended,
            // The log no longer goes on from what was read: read it whole.
            Ok(None) => return self.reload(),
            // A failed read is read whole once, then again each second until
            // it reads.
            Err(_) if self.lost => return,
            Err(_) => return self.reload(),
        };
        self.lost = false;
        // A frame another view recorded is not this server's to keep: a turn
        // here sends the session's own frame.
        let Appended {
            records, settings, ..
        } = appended;
        for (log, record) in records {
            // One frame per record, at the log length it ends at, so a client
            // that reads it has read the log that far. A record the hub
            // cannot hold is still in the log, and read again by a client
            // that reloads.
            let _ = self.hub.push_record(&record, log);
        }
        if let Some(settings) = settings {
            self.take_settings(settings);
        }
    }
    /// Read the log whole again: it no longer goes on from what was read, or
    /// it began elsewhere. A client reads the session again from the start,
    /// as the terminal UI shows its records again.
    fn reload(&mut self) {
        let (history, tail) = match session::follow(&self.path, &cancel::CANCELLED) {
            Ok(read) => read,
            Err(_) => {
                if !self.lost {
                    self.lost = true;
                    let _ = self.note("the log can no longer be followed");
                }
                return;
            }
        };
        if self.tail.as_ref().is_some_and(|tail| tail.bytes() > 0) {
            let _ = self.note("the log changed; shown again");
        }
        self.lost = false;
        // Read whole, so this server is current with it: what a client reads
        // next is the log as it is now.
        self.seen = Some(tail.bytes());
        let records: Vec<Record> = history.tail.iter().cloned().collect();
        self.tail = Some(tail);
        self.hub.clear();
        let _ = self.hub.seed(&records);
        if let Some(settings) = history.settings {
            self.take_settings(settings);
        }
    }
    /// The settings this server records: its name, profile, and effort.
    fn settings(&self) -> Settings {
        Settings {
            name: self.name.clone(),
            profile: self.cfg.name.clone(),
            effort: self.cfg.effort,
        }
    }
    /// Take the settings another view of the session recorded: its name,
    /// profile, and effort. One this server cannot take is noted, and its own
    /// kept, but not recorded: the user did not change it here.
    fn take_settings(&mut self, settings: Settings) {
        if self.settled.as_ref() == Some(&settings) {
            return;
        }
        if settings.name != self.name {
            self.name = settings.name.clone();
            let note = match &self.name {
                Some(name) => format!("name {name}"),
                None => "name cleared".into(),
            };
            let _ = self.note(&note);
        }
        if settings.profile != self.cfg.name || settings.effort != self.cfg.effort {
            let next = Config::load(&self.config_path, Some(&settings.profile))
                .and_then(|cfg| turn::continued(cfg, &self.cfg.cwd, settings.effort));
            match next {
                Ok(next) => {
                    let notes = [
                        (next.name != self.cfg.name).then(|| format!("profile {}", next.name)),
                        (next.effort != self.cfg.effort).then(|| {
                            let effort = next.effort.unwrap_or(Effort::Default);
                            format!("effort {}", effort.label())
                        }),
                    ];
                    self.cfg = next;
                    for note in notes.into_iter().flatten() {
                        let _ = self.note(&note);
                    }
                }
                Err(error) => {
                    let (profile, name) = (&settings.profile, error.name());
                    let _ = self.note(&format!("profile {profile} not followed: {name}"));
                }
            }
        }
        self.settled = Some(self.settings());
    }
    /// Answer `text` in a turn; while one runs it waits for the turn's next
    /// pause, as a prompt typed in the terminal UI does.
    fn send(&mut self, text: String) -> Result<()> {
        if self.busy {
            self.queue.push(&text)?;
            let first = text.lines().next().unwrap_or("").to_owned();
            return self.note(&format!("queued: {first}"));
        }
        self.start(Task::Prompt(text))
    }
    /// Run `task` on its own thread, reporting into the hub.
    fn start(&mut self, task: Task) -> Result<()> {
        // Report what another view appended first: the turn's own records
        // are then the only thing beyond the cursor, and following skips
        // them as the turn reports them itself.
        self.follow();
        let flag = Arc::new(Flag::new(false));
        self.hub.start(Arc::clone(&flag));
        let (cfg, path) = (self.cfg.clone(), self.path.clone());
        let (sessions, name, seen) = (self.sessions.clone(), self.name.clone(), self.seen);
        let (hub, queue, servers, clock) = (
            Arc::clone(&self.hub),
            Arc::clone(&self.queue),
            Arc::clone(&self.servers),
            self.clock.clone(),
        );
        let ask = self.ask;
        let turn_flag = Arc::clone(&flag);
        let spawned = std::thread::Builder::new()
            .name("turn".into())
            .spawn(move || {
                let asked = Arc::clone(&hub);
                let asking: Arc<turn::Ask> = Arc::new(move |label, request, why, flag| {
                    asked.ask(|id| approval(id, request, Some(label), why), ask, flag)
                });
                let mut seen = seen;
                let mut emit = |event| hub.push(&event);
                let mut approve = |request: &Call, why: &str| {
                    hub.ask(|id| approval(id, request, None, why), ask, &turn_flag)
                };
                let mut sink = Sink {
                    emit: &mut emit,
                    approve: Some(&mut approve),
                    ask: Some(asking),
                    queued: Some(&queue),
                    servers: &servers,
                    sessions: Some(&sessions),
                    seen: seen.as_mut(),
                };
                let result = turn::run(
                    &cfg,
                    &task,
                    &path,
                    name.as_deref(),
                    &mut sink,
                    &flag,
                    &clock,
                );
                // Prompts the turn never took come back rather than vanish.
                for text in queue.take() {
                    let first = text.lines().next().unwrap_or("");
                    let content = format!("not sent: {first}");
                    let _ = hub.push(&Event::Note { content });
                }
                hub.finish(Finished { result, seen });
            });
        match spawned {
            Ok(_) => {
                self.busy = true;
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
    /// Take what the turn left, once it is done: the state that owns it reads
    /// this before it does anything else.
    fn applied(&mut self) {
        // What a client read is what this server has seen: another view's
        // records are published as they come, and only delivery makes them
        // seen here. A prompt sent before the client read them answers
        // `SessionChanged`, which is the guard working.
        if let Some(delivered) = self.hub.delivered() {
            self.seen = Some(self.seen.unwrap_or(0).max(delivered));
        }
        let Some(finished) = self.hub.take_finished() else {
            return;
        };
        self.busy = false;
        if let Err(error) = &finished.result {
            // The client reads the `done` record; this is for the terminal
            // lh was started from.
            let _ = writeln!(std::io::stderr(), "lh: turn failed: {}", error.name());
        }
        if let Some(seen) = finished.seen {
            // The turn reported its own records as it wrote them: following
            // goes on from where it left the log. It wrote from where this
            // server had read, which is what it was given as `seen`.
            let start = self.seen.unwrap_or(0);
            if let Some(tail) = &mut self.tail {
                tail.wrote(start..seen);
            }
            // What is seen never goes back: the log may have grown past the
            // turn before this was taken.
            self.seen = Some(start.max(seen));
        }
        // The turn may have recorded settings of its own.
        self.settled = session::history(&self.path, &cancel::CANCELLED)
            .ok()
            .and_then(|history| history.settings);
    }
    /// Run a `:` command; true when the client must read the session again.
    fn command(&mut self, command: Command) -> Result<bool> {
        let (_, run) = COMMANDS
            .iter()
            .find(|(name, _)| *name == command.name)
            .ok_or(Error::new("UnknownCommand"))?;
        run(self, command.arg)
    }
    /// Record the settings the client changed, where they differ from the
    /// ones this server last read or wrote. A session that does not exist yet
    /// keeps them for its first turn.
    fn settle(&mut self) {
        let settings = self.settings();
        if self.busy || !self.path.exists() || self.settled.as_ref() == Some(&settings) {
            return;
        }
        match session::settle(
            &self.path,
            self.settled.as_ref(),
            &settings,
            None,
            &cancel::CANCELLED,
        ) {
            Ok(written) => {
                self.settled = Some(settings);
                self.wrote(written);
            }
            // The command stands; only its record failed.
            Err(error) => {
                let _ = self.note(&format!("{} not recorded", error.name()));
            }
        }
    }
    /// Send from `cfg` from now on. What the model sees is recorded when the
    /// session exists, so the next request carries it.
    fn adopt(&mut self, cfg: Config) -> Result<()> {
        let change = match self.path.exists() {
            true => {
                let change = turn::apply(&cfg, &self.path, &cancel::CANCELLED)?;
                // Applying wrote the settings and the frame: this server has
                // read up to there, so the next turn answers what it saw.
                let (_, follow) = session::follow(&self.path, &cancel::CANCELLED)?;
                self.seen = Some(follow.bytes());
                change
            }
            false => None,
        };
        let label = format!("profile {}", cfg.name);
        self.cfg = cfg;
        self.settle();
        match change {
            Some(change) => self.note(&format!("{label}; {change}")),
            None => self.note(&label),
        }
    }
    /// The configuration `:profile NAME` makes: the file read again, in this
    /// session's directory, at this effort where the profile offers it.
    fn next(&self, name: &str) -> Result<Config> {
        let next = Config::load(&self.config_path, Some(name))?;
        turn::continued(next, &self.cfg.cwd, self.cfg.effort)
    }
    /// Use the session at `path` with `cfg`, as a new one starts.
    fn open(&mut self, cfg: Config, path: PathBuf) -> Result<()> {
        let (history, tail) = session::follow(&path, &cancel::CANCELLED)?;
        let records: Vec<Record> = history.tail.iter().cloned().collect();
        let (skipped, settled) = (history.skipped, history.settings.clone());
        let name = settled.as_ref().and_then(|settings| settings.name.clone());
        self.cfg = cfg;
        self.path = path;
        self.name = name;
        self.settled = settled;
        self.seen = Some(tail.bytes());
        self.tail = Some(tail);
        self.hub.clear();
        self.hub.seed(&records)?;
        match skipped {
            0 => self.note(&format!("session {}", self.id())),
            count => self.note(&format!(
                "session {}; {count} earlier messages are not shown",
                self.id()
            )),
        }
    }
    /// Drop the last `count` prompts, as `:rewind` does. The terminal UI then
    /// edits the first one in `$EDITOR`; the client sends it again instead.
    fn rewind(&mut self, count: usize) -> Result<()> {
        let nothing = || Error::new("NothingToRewind");
        let (history, follow) = match session::follow(&self.path, &cancel::CANCELLED) {
            Err(error) if error.name() == "FileNotFound" => return Err(nothing()),
            read => read?,
        };
        if self.seen != Some(follow.bytes()) {
            return Err(Error::new("SessionChanged"));
        }
        let messages = &history.messages;
        let (index, prompt) = (messages.iter().enumerate())
            .filter(|(_, message)| message.typed())
            .nth_back(count.checked_sub(1).ok_or_else(nothing)?)
            .ok_or_else(nothing)?;
        let first = (prompt.content.as_deref().unwrap_or(""))
            .lines()
            .next()
            .unwrap_or("")
            .to_owned();
        let entries = (0..index).map(Entry::Keep).collect();
        let (_, written) = session::edit(&self.path, messages, entries, &cancel::CANCELLED)?;
        self.wrote(written);
        self.note(&format!("dropped {}: {first}", prompts(count)))
    }
}
/// `:help`: the grammar, as the terminal UI shows it.
fn help(serve: &mut Serve, _: Option<String>) -> Result<bool> {
    serve.note(command::HELP)?;
    Ok(false)
}
/// `:q` quits the terminal UI. The server stops with Ctrl-C in its terminal.
fn quit(_: &mut Serve, _: Option<String>) -> Result<bool> {
    Err(Error::new("UnsupportedCommand"))
}
/// `:new [TEXT]`: start a session, named TEXT.
fn new(serve: &mut Serve, name: Option<String>) -> Result<bool> {
    serve.idle()?;
    if name
        .as_deref()
        .is_some_and(|name| !config::valid_name(name))
    {
        return Err(Error::new("InvalidName"));
    }
    serve.hub.clear();
    serve.path = session::fresh(&serve.sessions)?;
    serve.name = name;
    serve.settled = None;
    serve.seen = Some(0);
    serve.tail = Some(session::Tail::new(&serve.path, 0));
    serve.lost = false;
    serve.note("new session")?;
    Ok(true)
}
/// `:name [TEXT]`: name this session, or clear the name.
fn name(serve: &mut Serve, name: Option<String>) -> Result<bool> {
    if name
        .as_deref()
        .is_some_and(|name| !config::valid_name(name))
    {
        return Err(Error::new("InvalidName"));
    }
    let note = match name.as_deref() {
        Some(name) => format!("name {name}"),
        None => "name cleared".into(),
    };
    serve.name = name;
    serve.settle();
    serve.note(&note)?;
    Ok(true)
}
/// `:profile [TEXT]`: switch profile. The web client does not ask about the
/// cost first; the note says what the switch does to the conversation.
fn profile(serve: &mut Serve, name: Option<String>) -> Result<bool> {
    serve.idle()?;
    let name = name.ok_or(Error::new("InvalidArgument"))?;
    let next = serve.next(&name)?;
    serve.adopt(next)?;
    Ok(true)
}
/// `:effort [VALUE]`: set the reasoning effort.
fn effort(serve: &mut Serve, value: Option<String>) -> Result<bool> {
    serve.idle()?;
    let value = value.ok_or(Error::new("InvalidArgument"))?;
    let mut next = serve.cfg.clone();
    next.set_effort(Effort::parse(&value).ok_or(Error::new("InvalidEffort"))?)?;
    serve.adopt(next)?;
    Ok(true)
}
/// `:session [TEXT]`: open a session by id.
fn session(serve: &mut Serve, id: Option<String>) -> Result<bool> {
    serve.idle()?;
    let id = id.ok_or(Error::new("InvalidArgument"))?;
    if !session::valid_id(&id) {
        return Err(Error::new("InvalidArgument"));
    }
    let path = session::find(&serve.sessions, &id)
        .ok_or_else(|| Error::new("UnknownSession").path(&serve.sessions.join(&id)))?;
    let cfg = turn::resume(&serve.config_path, &path, None, false)?
        .ok_or_else(|| Error::new("UnknownSession").path(&path))?;
    serve.open(cfg, path)?;
    Ok(true)
}
/// `:rewind [N]`: drop the last N prompts.
fn rewind(serve: &mut Serve, count: Option<String>) -> Result<bool> {
    serve.idle()?;
    let count = match count {
        Some(count) => count.parse().map_err(|_| Error::new("InvalidArgument"))?,
        None => 1,
    };
    serve.rewind(count)?;
    Ok(true)
}
/// `:compact [TEXT]`: summarize and drop the work so far.
fn compact(serve: &mut Serve, text: Option<String>) -> Result<bool> {
    serve.idle()?;
    serve.start(Task::Compact(text))?;
    Ok(false)
}

/// The call as the client reads it: the command, the MCP call, or the message
/// to a child. The terminal UI builds the same text for its own prompt.
fn approval(id: u64, request: &Call, child: Option<&str>, why: &str) -> Event {
    let call = match request {
        Call::Shell(call) => call.command.clone(),
        Call::Mcp(call) => {
            let mut text = format!(
                "{} {}",
                call.server,
                call.tool.as_deref().unwrap_or_default()
            );
            let arguments = Value::Object(call.arguments.clone().unwrap_or_default());
            for line in serde_json::to_string_pretty(&arguments)
                .unwrap_or_default()
                .lines()
            {
                text = text + "\n" + line;
            }
            text
        }
        Call::Agent(call) => {
            let mut text = conversation::agent_text(&call.action);
            if let AgentAction::Send {
                name,
                profile,
                prompt,
                ..
            } = &call.action
            {
                text = format!("agent {name} ({})", profile.as_deref().unwrap_or_default());
                for line in prompt.lines() {
                    text = text + "\n" + line;
                }
            }
            text
        }
    };
    Event::Approval {
        id,
        tool_call_id: request.tool_call_id().to_owned(),
        call,
        why: why.to_owned(),
        child: child.map(str::to_owned),
    }
}
/// `N prompts`, or one.
fn prompts(count: usize) -> String {
    match count {
        1 => "1 prompt".into(),
        count => format!("{count} prompts"),
    }
}

/// The request body, as JSON and nothing else: a page from another origin
/// cannot send this content type without a preflight lh never answers, so
/// nothing but the client can ask for a turn.
fn body<T: serde::de::DeserializeOwned>(request: &http::Request) -> Result<T> {
    let kind = request.header("content-type").map(|value| {
        value
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    });
    if kind.as_deref() != Some("application/json") {
        return Err(Error::new("InvalidContentType"));
    }
    json::parse(&request.body)
}
/// What `POST /prompt` carries.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    text: String,
}
/// What `POST /answer` carries.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    id: u64,
    choice: Choice,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Choice {
    Allow,
    Deny,
    Cancel,
}

/// One request, routed. A failure is answered as JSON, never as a connection
/// that ends without a word.
fn route(serve: &Arc<Mutex<Serve>>, request: http::Request, mut stream: TcpStream) -> Result<()> {
    let (method, path) = (request.method.clone(), request.path().to_owned());
    let result = match (method.as_str(), path.as_str()) {
        ("GET", "/") => http::reply(
            &mut stream,
            200,
            "text/html; charset=utf-8",
            CLIENT.as_bytes(),
        ),
        ("GET", "/events") => return events(serve, &request, stream),
        ("GET", "/commands") => commands(&mut stream),
        ("GET", "/sessions") => sessions(serve, &mut stream),
        ("POST", "/prompt") => prompt(serve, &request, &mut stream),
        ("POST", "/answer") => answer(serve, &request, &mut stream),
        ("POST", "/cancel") => cancel(serve, &mut stream),
        (_, "/" | "/events" | "/commands" | "/sessions" | "/prompt" | "/answer" | "/cancel") => {
            Err(Error::new("MethodNotAllowed"))
        }
        ("GET", name) if name.starts_with("/artifact/") => {
            artifact(serve, &name["/artifact/".len()..], &mut stream)
        }
        _ => Err(Error::new("NotFound")),
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) => http::json(
            &mut stream,
            http::status(&error),
            &json!({"error": error.name()}),
        ),
    }
}
/// `GET /events`: the events after `from`, then the ones that come. The
/// stream ends with the connection; a client that reconnects sends the id of
/// the last event it read.
fn events(serve: &Arc<Mutex<Serve>>, request: &http::Request, mut stream: TcpStream) -> Result<()> {
    // A client that reconnects itself sends the id of the last event it
    // read; one that opens the stream afresh says where from.
    let from = match request
        .header("last-event-id")
        .or_else(|| request.query("from"))
    {
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| Error::new("InvalidArgument"))?,
        None => 0,
    };
    let hub = serve.lock().unwrap_or_else(|e| e.into_inner()).hub.clone();
    http::events(&mut stream)?;
    let mut at = from;
    let mut idle = 0;
    while cancel::check(&cancel::CANCELLED).is_ok() {
        // A client that went away holds no connection and has seen nothing
        // of what comes next.
        if http::gone(&stream) {
            break;
        }
        let frames = hub.read(at, hub::WAIT);
        match frames.is_empty() {
            // Nothing to say, and nothing said for a while: the client must
            // know lh is there.
            true => {
                idle += 1;
                if idle >= hub::PING {
                    idle = 0;
                    stream.write_all(b": ping\n\n")?;
                }
            }
            false => {
                idle = 0;
                for (end, bytes) in frames {
                    stream.write_all(&bytes)?;
                    at = end;
                }
                // Sent, so a client that reads its stream has read the log
                // that far; one that never reads it has not.
                hub.sent(at);
            }
        }
        stream.flush()?;
    }
    Ok(())
}
/// `GET /commands`: the `:` grammar, for the client's palette.
fn commands(stream: &mut TcpStream) -> Result<()> {
    let list: Vec<Value> = (command::entries())
        .map(|(name, usage, what)| json!({"name": name, "usage": usage, "what": what}))
        .collect();
    http::json(stream, 200, &list)
}
/// `GET /sessions`: the newest sessions, and which one this is.
fn sessions(serve: &Arc<Mutex<Serve>>, stream: &mut TcpStream) -> Result<()> {
    let serve = serve.lock().unwrap_or_else(|e| e.into_inner());
    let inventory = file::missing(session::inventory(&serve.sessions, SESSION_LIMIT))?;
    let current = serve.id();
    let list: Vec<Value> = match &inventory {
        Some(inventory) => (inventory.entries.iter())
            .map(|entry| {
                json!({
                    "id": entry.id,
                    "name": entry.settings.as_ref().and_then(|settings| settings.name.clone()),
                    "profile": entry.settings.as_ref().map(|settings| settings.profile.clone()),
                    "created_ms": entry.created_ms,
                    "cwd": entry.cwd.to_string_lossy(),
                    "current": entry.id == current,
                    "busy": session::busy(&entry.path),
                })
            })
            .collect(),
        None => Vec::new(),
    };
    http::json(
        stream,
        200,
        &json!({"current": current, "sessions": list, "name": serve.name}),
    )
}
/// `POST /prompt`: a prompt, or a `:` command.
fn prompt(
    serve: &Arc<Mutex<Serve>>,
    request: &http::Request,
    stream: &mut TcpStream,
) -> Result<()> {
    let asked: Asked = body(request)?;
    if !crate::text::valid(&asked.text, PROMPT_LIMIT) {
        return Err(Error::new("InvalidPrompt"));
    }
    let mut serve = serve.lock().unwrap_or_else(|e| e.into_inner());
    serve.applied();
    let reload = match asked.text.strip_prefix(':') {
        Some(line) => serve.command(command::parse(line)?)?,
        None => {
            serve.send(asked.text)?;
            false
        }
    };
    http::json(stream, 200, &json!({"ok": true, "reload": reload}))
}
/// `POST /answer`: the answer to a call that waits.
fn answer(
    serve: &Arc<Mutex<Serve>>,
    request: &http::Request,
    stream: &mut TcpStream,
) -> Result<()> {
    let answer: Answer = body(request)?;
    let choice = match answer.choice {
        Choice::Allow => Approval::AllowOnce,
        Choice::Deny => Approval::Deny,
        Choice::Cancel => Approval::Cancelled,
    };
    let hub = serve.lock().unwrap_or_else(|e| e.into_inner()).hub.clone();
    http::json(stream, 200, &json!({"ok": hub.answer(answer.id, choice)}))
}
/// `POST /cancel`: stop the turn that runs.
fn cancel(serve: &Arc<Mutex<Serve>>, stream: &mut TcpStream) -> Result<()> {
    let hub = serve.lock().unwrap_or_else(|e| e.into_inner()).hub.clone();
    http::json(stream, 200, &json!({"ok": hub.cancel()}))
}
/// `GET /artifact/NAME`: what a call's output was saved as, in this session.
/// Only the names lh gives its own files are served, so no request can reach
/// another file.
fn artifact(serve: &Arc<Mutex<Serve>>, name: &str, stream: &mut TcpStream) -> Result<()> {
    let number = name
        .strip_prefix("tool-")
        .and_then(|rest| rest.strip_suffix(".bin"))
        .filter(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        .ok_or(Error::new("NotFound"))?;
    let path = serve
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .path
        .join(format!("tool-{number}.bin"));
    let bytes = file::read_bytes(&path, ARTIFACT_LIMIT)?;
    http::reply(stream, 200, "text/plain; charset=utf-8", &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        conversation::{Message, Role},
        test_support::{HANG, Peer, call, chat, config, records, response, tempdir, write},
    };
    use serde_json::Value;
    use std::{
        cell::Cell,
        io::{BufRead, BufReader, Read, Write},
        net::TcpStream,
        sync::atomic::{AtomicBool, Ordering},
        thread,
        time::Instant,
    };

    /// A server on a loopback port, and the flag that stops it.
    struct Server {
        port: u16,
        stop: Arc<AtomicBool>,
        dir: PathBuf,
        /// The clock the server and its turn share: a test moves it.
        clock: Clock,
        /// The offset the last event stream ended at: the next one resumes
        /// there, as the client does with the id of the last event it read.
        at: Cell<u64>,
    }
    impl Server {
        /// One request: its status, and its body.
        fn request(&self, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
            let body = body.unwrap_or("");
            self.raw(&format!(
                "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1\r\n\
                 content-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            ))
        }
        /// A request as written: the client's content type is part of it.
        fn raw(&self, request: &str) -> (u16, Value) {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            stream.set_read_timeout(Some(HANG)).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let (head, body) = text.split_once("\r\n\r\n").expect("a whole response");
            let status = head.split(' ').nth(1).unwrap().parse().unwrap();
            (status, serde_json::from_str(body).unwrap_or(Value::Null))
        }
        /// The event stream, as the client reads it: `open` runs once it is
        /// open, `act` after each event, and the stream ends when `until`
        /// holds.
        fn events(
            &self,
            open: impl FnOnce(),
            act: impl FnMut(&[Value]),
            until: impl Fn(&[Value]) -> bool,
        ) -> Vec<Value> {
            let request = format!(
                "GET /events?from={} HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n",
                self.at.get()
            );
            self.stream(&request, open, act, until)
        }
        /// The stream a client that reconnects opens: it names the id of the
        /// last event it read, not a query.
        fn resumed(
            &self,
            last: u64,
            act: impl FnMut(&[Value]),
            until: impl Fn(&[Value]) -> bool,
        ) -> Vec<Value> {
            let request =
                format!("GET /events HTTP/1.1\r\nhost: 127.0.0.1\r\nlast-event-id: {last}\r\n\r\n");
            self.stream(&request, || {}, act, until)
        }
        fn stream(
            &self,
            request: &str,
            open: impl FnOnce(),
            mut act: impl FnMut(&[Value]),
            until: impl Fn(&[Value]) -> bool,
        ) -> Vec<Value> {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while let Ok(read) = reader.read_line(&mut line) {
                assert!(read > 0, "the stream ended before its head");
                let head = std::mem::take(&mut line);
                if head == "\r\n" {
                    break;
                }
            }
            open();
            let mut events: Vec<Value> = Vec::new();
            let mut data = String::new();
            let deadline = Instant::now() + HANG;
            while !until(&events) {
                assert!(Instant::now() < deadline, "no such event in {events:?}");
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(error) => panic!("{error}"),
                }
                let line = line.trim_end_matches(['\r', '\n']);
                match (line.strip_prefix("data: "), line.strip_prefix("id: ")) {
                    (Some(json), _) => data = json.to_owned(),
                    (None, Some(id)) => self.at.set(id.parse().unwrap()),
                    (None, None) if line.is_empty() && !data.is_empty() => {
                        events.push(serde_json::from_str(&data).unwrap());
                        data.clear();
                        act(&events);
                    }
                    (None, None) => {}
                }
            }
            events
        }
        /// The session this server serves.
        fn session(&self) -> PathBuf {
            let (_, list) = self.request("GET", "/sessions", None);
            self.dir
                .join("sessions")
                .join(list["current"].as_str().unwrap())
        }
        /// The records of that session.
        fn log(&self) -> Vec<Value> {
            records(&self.session().join("conversation.jsonl"))
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }
    /// `dir/config.json` sending to `url` with `model`, as a file edit.
    fn remade(dir: &Path, url: &str, policy: Value, model: &str) {
        let config = config(json!({
            "allow_http": true,
            "cwd": dir,
            "environment": ["/bin/sh", "-c"],
            "endpoint": format!("{url}/model"),
            "model": model,
            "policy": policy,
        }));
        write(&dir.join("config.json"), config);
    }
    /// `dir/config.json` sending to `url`, and a server over `dir`.
    fn start(dir: &Path, url: &str, policy: Value, ask: Duration) -> Server {
        remade(dir, url, policy.clone(), "fixture");
        let path = dir.join("config.json");
        let cfg = Config::load(&path, None).unwrap();
        let sessions = dir.join("sessions");
        let clock = Clock::test(None);
        let mut serve = Serve::new(cfg, &path, &sessions, None, None, clock.clone()).unwrap();
        serve.ask = ask;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        thread::spawn(move || serve.listen(listener, &flag).unwrap());
        Server {
            port,
            stop,
            dir: dir.to_owned(),
            clock,
            at: Cell::new(0),
        }
    }
    fn server(dir: &Path, url: &str, policy: Value) -> Server {
        start(dir, url, policy, ASK)
    }

    #[test]
    fn every_command_the_grammar_has_is_wired() {
        let wired: Vec<&str> = COMMANDS.iter().map(|(name, _)| *name).collect();
        let grammar: Vec<&str> = (command::entries()).map(|(name, _, _)| name).collect();
        assert_eq!(wired, grammar);
    }

    #[test]
    fn the_client_and_its_grammar_are_served() {
        let tmp = tempdir();
        let peer = Peer::start(Vec::new());
        let server = server(tmp.path(), &peer.url, json!({}));
        let (status, _) = server.request("GET", "/", None);
        assert_eq!(status, 200);
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nhost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut page = String::new();
        stream.read_to_string(&mut page).unwrap();
        assert!(
            page.contains("EventSource"),
            "the client, not something else"
        );
        assert!(page.contains("/events"), "{page}");
        let (status, commands) = server.request("GET", "/commands", None);
        assert_eq!(status, 200);
        let first = &commands[0];
        assert_eq!(first["name"], "new");
        assert_eq!(first["usage"], "new [TEXT]");
        assert!(
            first["what"]
                .as_str()
                .unwrap()
                .starts_with("start a new session")
        );
        for status in [
            server.request("GET", "/nope", None).0,
            server.request("POST", "/", None).0,
            server.request("GET", "/artifact/tool-0.bin", None).0,
            server
                .request("GET", "/artifact/../conversation.jsonl", None)
                .0,
            server.request("GET", "/artifact/tool-.bin", None).0,
        ] {
            assert!(
                status == 404 || status == 405,
                "a request lh does not answer: {status}"
            );
        }
        // A body another origin could send without a preflight is refused.
        let (status, body) = server.raw(
            "POST /prompt HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-type: text/plain\r\n\
             content-length: 16\r\nconnection: close\r\n\r\n{\"text\":\"hello\"}",
        );
        assert_eq!(status, 400);
        assert_eq!(body["error"], "InvalidContentType");
        let (status, body) = server.request("POST", "/prompt", Some("{}"));
        assert_eq!(status, 400);
        assert_eq!(body["error"], "InvalidJson");
    }

    #[test]
    fn a_prompt_runs_a_turn_and_the_stream_reports_it() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let events = server.events(
            || {
                let (status, body) = server.request("POST", "/prompt", Some(r#"{"text":"hello"}"#));
                assert_eq!(status, 200);
                assert_eq!(body["reload"], false);
            },
            |_| {},
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        let text: String = (events.iter())
            .filter(|event| event["type"] == "text")
            .map(|event| event["content"].as_str().unwrap())
            .collect();
        assert_eq!(text, "finished");
        let done = events.last().unwrap();
        assert_eq!(done["outcome"], "completed");
        // The same records the terminal UI keeps, and the listing.
        let log = server.log();
        assert!(
            log.iter().any(
                |record| record["type"] == "message" && record["message"]["content"] == "hello"
            )
        );
        assert!(
            log.iter()
                .any(|record| record["type"] == "done" && record["outcome"] == "completed")
        );
        let (_, list) = server.request("GET", "/sessions", None);
        assert_eq!(list["current"], list["sessions"][0]["id"]);
        assert_eq!(list["sessions"][0]["profile"], "fixture");
        assert_eq!(list["sessions"][0]["current"], true);
        assert_eq!(list["sessions"][0]["busy"], false);
    }

    #[test]
    fn a_call_that_asks_waits_for_an_answer() {
        let tmp = tempdir();
        let calls = json!([call(0, "call-1", "echo asked")]);
        let peer = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({}));
        let answered = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&answered);
        let events = server.events(
            || {
                assert_eq!(
                    server
                        .request("POST", "/prompt", Some(r#"{"text":"run it"}"#))
                        .0,
                    200
                );
            },
            |events| {
                for event in events.iter().filter(|event| event["type"] == "approval") {
                    if !flag.swap(true, Ordering::Relaxed) {
                        let body = json!({"id": event["id"], "choice": "allow"}).to_string();
                        let (status, answer) = server.request("POST", "/answer", Some(&body));
                        assert_eq!(status, 200);
                        assert_eq!(answer["ok"], true);
                    }
                }
            },
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        let asked = (events.iter())
            .find(|event| event["type"] == "approval")
            .expect("the call waits");
        assert_eq!(asked["call"], "echo asked");
        assert!(asked["why"].as_str().unwrap().contains("rule"), "{asked}");
        assert_eq!(asked["tool_call_id"], "call-1");
        let log = server.log();
        let policy = (log.iter())
            .find(|record| record["type"] == "policy")
            .expect("the decision is in the log");
        assert_eq!(policy["decision"], "ask");
        assert_eq!(policy["approval"], "allow_once");
        assert_eq!(policy["command"], "echo asked");
        // The call ran, and its output is served by name.
        let (status, output) = server.raw("GET /artifact/tool-0.bin HTTP/1.1\r\nhost: x\r\n\r\n");
        assert_eq!(status, 200);
        assert_eq!(output, Value::Null, "the output is text, not JSON");
    }

    #[test]
    fn a_call_nobody_answers_cancels_the_turn() {
        let tmp = tempdir();
        let calls = json!([call(0, "call-1", "echo never")]);
        let peer = Peer::start(vec![response(&chat(Some(calls)))]);
        let server = start(tmp.path(), &peer.url, json!({}), Duration::from_millis(50));
        let events = server.events(
            || {
                assert_eq!(
                    server
                        .request("POST", "/prompt", Some(r#"{"text":"run it"}"#))
                        .0,
                    200
                );
            },
            |events| {
                // Nobody watches: the call waits, and the clock is the only
                // thing that moves on.
                if events.iter().any(|event| event["type"] == "approval") {
                    server.clock.advance(Duration::from_millis(60));
                }
            },
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        assert!(
            events.iter().any(|event| event["type"] == "approval"),
            "{events:?}"
        );
        let done = events.last().unwrap();
        assert_eq!(done["error"], "Cancelled");
        // Nothing ran, and the log says so.
        let log = server.log();
        let call = (log.iter())
            .find(|record| record["type"] == "message" && record["message"]["role"] == "tool")
            .expect("the call is recorded as it ended");
        assert_eq!(call["message"]["result"]["status"], "skipped");
    }

    #[test]
    fn a_second_prompt_waits_for_the_turn_to_pause() {
        let tmp = tempdir();
        let mut first = true;
        let peer = Peer::serve(2, move |_, stream| {
            // The first reply is slow enough that the second prompt arrives
            // while the turn holds the session.
            if std::mem::replace(&mut first, false) {
                thread::sleep(Duration::from_millis(300));
            }
            let _ = stream.write_all(&response(&chat(None)));
        });
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let events = server.events(
            || {
                assert_eq!(
                    server
                        .request("POST", "/prompt", Some(r#"{"text":"one"}"#))
                        .0,
                    200
                );
                assert_eq!(
                    server
                        .request("POST", "/prompt", Some(r#"{"text":"two"}"#))
                        .0,
                    200
                );
            },
            |_| {},
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "note" && event["content"] == "queued: two"),
            "{events:?}"
        );
        let done = (events.iter())
            .find(|event| event["type"] == "done")
            .expect("a done record");
        assert_eq!(done["outcome"], "completed", "{events:?}");
        // The turn took it in at its next pause: one turn, two prompts.
        let log = server.log();
        let prompts: Vec<&str> = (log.iter())
            .filter(|record| record["type"] == "message" && record["message"]["role"] == "user")
            .filter_map(|record| record["message"]["content"].as_str())
            .collect();
        assert_eq!(prompts, ["one", "two"]);
    }

    #[test]
    fn a_cancel_stops_the_turn_and_gives_back_a_queued_prompt() {
        let tmp = tempdir();
        let peer = Peer::serve(1, |_, stream| {
            thread::sleep(Duration::from_secs(1));
            let _ = stream.write_all(&response(&chat(None)));
        });
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let mut stopped = false;
        let events = server.events(
            || {
                assert_eq!(
                    server
                        .request("POST", "/prompt", Some(r#"{"text":"slow"}"#))
                        .0,
                    200
                );
            },
            |events| {
                if !stopped && events.iter().any(|event| event["type"] == "message") {
                    stopped = true;
                    assert_eq!(
                        server
                            .request("POST", "/prompt", Some(r#"{"text":"second"}"#))
                            .0,
                        200
                    );
                    let (_, body) = server.request("POST", "/cancel", None);
                    assert_eq!(body["ok"], true);
                }
            },
            |events| {
                let ended = events
                    .iter()
                    .any(|event| event["type"] == "done" && event["error"] == "Cancelled");
                // The prompt the turn never took comes back rather than
                // vanishing, with the turn's own report.
                let returned = events
                    .iter()
                    .any(|event| event["type"] == "note" && event["content"] == "not sent: second");
                ended && returned
            },
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "note" && event["content"] == "queued: second"),
            "{events:?}"
        );
    }

    #[test]
    fn a_command_that_writes_the_log_leaves_the_next_turn_able_to_run() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let turn = |prompt: &str| {
            let body = json!({"text": prompt}).to_string();
            server.events(
                || assert_eq!(server.request("POST", "/prompt", Some(&body)).0, 200),
                |_| {},
                |events| events.iter().any(|event| event["type"] == "done"),
            )
        };
        // The first turn is the one that makes the session.
        assert_eq!(turn("hello").last().unwrap()["outcome"], "completed");
        // The file changed on disk, so `:profile` records a new frame while
        // the settings stay as they are: the log grew, and no settings
        // record says so.
        remade(
            tmp.path(),
            &peer.url,
            json!({"shell": "allow"}),
            "fixture-2",
        );
        let before = server.log().len();
        let (status, body) =
            server.request("POST", "/prompt", Some(r#"{"text":":profile fixture"}"#));
        assert_eq!(status, 200);
        assert_eq!(body["reload"], true);
        assert!(server.log().len() > before, "the frame was recorded");
        let events = turn("again");
        assert_eq!(events.last().unwrap()["outcome"], "completed", "{events:?}");
    }

    #[test]
    fn a_command_runs_and_says_what_it_did() {
        let tmp = tempdir();
        let peer = Peer::start(Vec::new());
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let (status, body) = server.request("POST", "/prompt", Some(r#"{"text":":name plan"}"#));
        assert_eq!(status, 200);
        assert_eq!(body["reload"], true);
        let (status, body) = server.request("POST", "/prompt", Some(r#"{"text":":help"}"#));
        assert_eq!(status, 200);
        assert_eq!(body["reload"], false);
        for (line, name) in [(":bogus", "UnknownCommand"), (":q", "UnsupportedCommand")] {
            let (status, body) =
                server.request("POST", "/prompt", Some(&json!({"text": line}).to_string()));
            assert_eq!(status, 400, "{line}");
            assert_eq!(body["error"], name);
        }
        // A command that cannot work yet says which.
        let (status, body) = server.request("POST", "/prompt", Some(r#"{"text":":rewind 1"}"#));
        assert_eq!(status, 400);
        assert_eq!(body["error"], "NothingToRewind");
        // A session that does not exist yet keeps its name for its first turn.
        let (_, list) = server.request("GET", "/sessions", None);
        assert_eq!(list["name"], "plan");
    }

    /// A record another view of the session appends.
    fn said(text: &str) -> Record {
        Record::Message {
            message: Message::text(Role::User, text.into()),
        }
    }
    /// The settings another view of the session records.
    fn named(name: &str) -> Record {
        Record::Settings(Settings {
            name: Some(name.into()),
            profile: "fixture".into(),
            effort: None,
        })
    }
    /// Another view of the session this server serves, holding its log.
    fn viewer(server: &Server) -> session::Session {
        let (mut view, _) = session::Session::open(&server.session()).unwrap();
        view.load(&cancel::CANCELLED).unwrap();
        view
    }
    /// One turn: the prompt, and the events until its `done`.
    fn turn_of(server: &Server, prompt: &str) -> Vec<Value> {
        let body = json!({"text": prompt}).to_string();
        server.events(
            || assert_eq!(server.request("POST", "/prompt", Some(&body)).0, 200),
            |_| {},
            |events| events.iter().any(|event| event["type"] == "done"),
        )
    }
    /// How many events of `kind` the stream sent.
    fn count(events: &[Value], kind: &str) -> usize {
        (events.iter())
            .filter(|event| event["type"] == kind)
            .count()
    }
    /// The prompts the stream sent, in order.
    fn asked(events: &[Value]) -> Vec<&str> {
        (events.iter())
            .filter(|event| event["type"] == "message" && event["message"]["role"] == "user")
            .filter_map(|event| event["message"]["content"].as_str())
            .collect()
    }

    #[test]
    fn another_views_records_reach_the_stream_in_order() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        // One turn makes the session this server serves.
        turn_of(&server, "hello");
        let mut view = viewer(&server);
        let events = server.events(
            || {
                view.append(said("from the terminal")).unwrap();
                view.append(named("shared")).unwrap();
            },
            |_| {},
            |events| {
                events
                    .iter()
                    .any(|event| event["type"] == "note" && event["content"] == "name shared")
            },
        );
        // Both arrive, as the log holds them, and the settings are taken.
        let kinds: Vec<&str> = (events.iter())
            .filter_map(|event| event["type"].as_str())
            .collect();
        let message = kinds.iter().position(|kind| *kind == "message");
        let settings = kinds.iter().position(|kind| *kind == "settings");
        assert!(message < settings, "{kinds:?}");
        assert_eq!(asked(&events), ["from the terminal"]);
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "note" && event["content"] == "name shared"),
            "{events:?}"
        );
        let (_, list) = server.request("GET", "/sessions", None);
        assert_eq!(list["name"], "shared");
        // What a client read is what this server has seen: a prompt of its
        // own runs, though the log grew under it.
        drop(view);
        let events = turn_of(&server, "mine");
        let done = events.last().expect("a done record");
        assert_eq!(done["outcome"], "completed", "{events:?}");
    }

    #[test]
    fn a_prompt_the_client_has_not_read_the_log_for_is_refused() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        turn_of(&server, "hello");
        // The stream the turn read is closed, and nothing reads the log
        // again: the prompt would answer what no client saw, so the turn
        // refuses, and the log is left alone.
        thread::sleep(Duration::from_millis(1200));
        let mut view = viewer(&server);
        view.append(said("from the terminal")).unwrap();
        drop(view);
        let (status, _) = server.request("POST", "/prompt", Some(r#"{"text":"mine"}"#));
        assert_eq!(status, 200);
        let refused = server.events(
            || {},
            |_| {},
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        let done = refused.last().expect("a done record");
        assert_eq!(done["error"], "SessionChanged", "{refused:?}");
        assert_eq!(asked(&refused), ["from the terminal"]);
        // Once a client has read the log, the same prompt runs.
        let events = turn_of(&server, "mine");
        let done = events.last().expect("a done record");
        assert_eq!(done["outcome"], "completed", "{events:?}");
    }

    #[test]
    fn a_turn_reports_each_of_its_records_once() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let events = turn_of(&server, "hello");
        assert_eq!(count(&events, "started"), 1, "{events:?}");
        assert_eq!(count(&events, "done"), 1, "{events:?}");
        assert_eq!(asked(&events), ["hello"]);
        // The turn reported its own records as it wrote them: the reader
        // that follows the log has nothing to add, a second later or ever.
        thread::sleep(Duration::from_millis(1500));
        let second = turn_of(&server, "again");
        assert_eq!(count(&second, "started"), 1, "{second:?}");
        assert_eq!(count(&second, "done"), 1, "{second:?}");
        assert_eq!(asked(&second), ["again"], "{second:?}");
    }

    #[test]
    fn a_client_that_reconnects_resumes_where_it_stopped() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        turn_of(&server, "hello");
        let mut view = viewer(&server);
        let first = server.events(
            || view.append(said("one")).unwrap(),
            |_| {},
            |events| count(events, "message") == 1,
        );
        assert_eq!(asked(&first), ["one"]);
        let last = server.at.get();
        // Another view appends while nothing reads; the client comes back
        // with the id of the last event it read, and reads only what came
        // after it.
        view.append(said("two")).unwrap();
        let second = server.resumed(last, |_| {}, |events| count(events, "message") == 1);
        assert_eq!(asked(&second), ["two"], "{second:?}");
    }
}
