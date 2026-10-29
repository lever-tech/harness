//! `lh serve`: session-qualified browser views over local HTTP or a private
//! Unix backend for a same-host authenticated TLS proxy.
//! A persistent browser entry and view of the same local authority as the
//! terminal. Loopback TCP requires a per-start private-file capability;
//! external authenticated HTTPS ingress uses the private Unix backend.
mod http;
mod local;
mod socket;

use crate::{
    cancel,
    clock::Clock,
    config::Config,
    conversation::PROMPT_LIMIT,
    error::{Error, Result},
    file, json,
    policy::Approval,
    runtime::{Client, Failure, Question, Receipt, Returned},
    session::{self, Entry, Record, Settings},
    turn::{self, Event, Task},
    ui::command::{self, Command},
    wire::Effort,
};
use http::Stream;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Write,
    net::SocketAddr,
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
/// Transient notes one view keeps for the clients that read after them.
const NOTE_COUNT: usize = 64;
/// Warnings one view keeps: the authority's own memory, bounded the same way.
const WARNING_COUNT: usize = 256;
/// How long a stream waits before it looks at the session's files again. The
/// live file has no one to tell a reader that a line was written.
const STREAM_WAIT: Duration = Duration::from_millis(40);
/// How many such waits pass with nothing to say before the stream says it is
/// there, so nothing in between takes it for gone.
const STREAM_PING: usize = 25;
/// The client: one file, no build step, served as it is.
const CLIENT: &str = include_str!("serve/client.html");

/// What one `/` command does here, and whether the client must read the
/// session again.
type Run = fn(&mut View, Option<String>) -> Result<bool>;
enum CommandAction {
    New,
    Session,
    Compact,
    Apply(Run),
}
/// Every `/` command and what the web client does with it. The grammar is
/// `command::HELP`; this is the other half, and a test holds the two
/// together.
const COMMANDS: &[(&str, CommandAction)] = &[
    ("new", CommandAction::New),
    ("name", CommandAction::Apply(name)),
    ("profile", CommandAction::Apply(profile)),
    ("effort", CommandAction::Apply(effort)),
    ("environment", CommandAction::Apply(environment)),
    ("session", CommandAction::Session),
    ("rewind", CommandAction::Apply(rewind)),
    ("remove", CommandAction::Apply(remove)),
    ("compact", CommandAction::Compact),
    ("help", CommandAction::Apply(help)),
    ("q", CommandAction::Apply(quit)),
];

/// At most eight HTTP session adapters, below the runtime's 32 sessions / 64
/// clients. Fresh, uncreated session reservations occupy the same slots.
const VIEW_LIMIT: usize = 8;
type SharedView = Arc<Mutex<View>>;
#[derive(Default)]
struct Views {
    entries: BTreeMap<String, (SharedView, u64)>,
    used: u64,
}
impl Views {
    fn get(&mut self, id: &str) -> Option<SharedView> {
        let (view, used) = self.entries.get_mut(id)?;
        self.used += 1;
        *used = self.used;
        Some(view.clone())
    }
    /// Return the evicted adapter so its connection closes after unlocking
    /// the map. Requests and event streams pin their Arc until they end.
    fn insert(&mut self, id: String, view: SharedView) -> Result<Option<SharedView>> {
        let evicted = if self.entries.len() >= VIEW_LIMIT {
            let victim = self
                .entries
                .iter()
                .filter(|(_, (view, _))| Arc::strong_count(view) == 1)
                .min_by_key(|(_, (_, used))| *used)
                .map(|(id, _)| id.clone())
                .ok_or(Error::new("ViewLimit"))?;
            self.entries.remove(&victim).map(|(view, _)| view)
        } else {
            None
        };
        self.used += 1;
        self.entries.insert(id, (view, self.used));
        Ok(evicted)
    }
}

/// A prepared loopback endpoint. Acquire before applying explicit session
/// settings, just like Private::bind. Either standard loopback address selects
/// the port; both families are held before minting an unpredictable origin.
/// The owned private startup link is removed on drop.
pub struct Local {
    bound: local::Bound,
    host: String,
    capability: Arc<local::Capability>,
    link: local::Link,
}
impl Local {
    pub fn bind(state_root: &Path, address: SocketAddr) -> Result<Self> {
        local_bind(address)?;
        let bound = local::Bound::bind(address.port())?;
        let port = bound.ipv4.local_addr()?.port();
        // Origin and Bearer entropy are independent, and minted only after
        // every available localhost resolver destination is exclusively held.
        let host = local::host(port)?;
        let capability = Arc::new(local::Capability::new()?);
        let link = capability.link(state_root, port, &host)?;
        Ok(Self {
            bound,
            host,
            capability,
            link,
        })
    }
    fn announce(&self, out: &mut impl Write) -> Result<()> {
        writeln!(out, "lh: {}", self.link.path().display())?;
        Ok(())
    }
}

/// A checked and acquired private ingress backend. Construct it before
/// applying explicit session changes, so invalid ingress has no log effects.
pub struct Private {
    backend: socket::Bound,
    access: Access,
}
impl Private {
    pub fn bind(path: &Path, origin: &str) -> Result<Self> {
        let access = Access::proxy(origin)?;
        Ok(Self {
            backend: socket::Bound::bind(path)?,
            access,
        })
    }
}

/// A persistent listener, not a persistent session execution owner. Selection
/// belongs to /s/ID/ pages; the bounded map contains only transport adapters.
pub struct Serve {
    cfg: Config,
    config_path: PathBuf,
    sessions: PathBuf,
    initial: String,
    initial_path: PathBuf,
    clock: Clock,
    views: Mutex<Views>,
}
impl Serve {
    pub fn new(
        cfg: Config,
        config_path: &Path,
        sessions: &Path,
        selected: Option<&Path>,
        name: Option<String>,
        clock: Clock,
    ) -> Result<Self> {
        let view = View::new(
            cfg.clone(),
            config_path,
            sessions,
            selected,
            name,
            clock.clone(),
        )?;
        let initial = view.id();
        if !web_id(&initial) {
            return Err(Error::new("InvalidArgument"));
        }
        let initial_path = view.path.clone();
        let mut views = Views::default();
        views.insert(initial.clone(), Arc::new(Mutex::new(view)))?;
        Ok(Self {
            cfg,
            config_path: config_path.into(),
            sessions: sessions.into(),
            initial,
            initial_path,
            clock,
            views: Mutex::new(views),
        })
    }
    fn view(&self, id: &str) -> Result<SharedView> {
        if !web_id(id) {
            return Err(Error::new("InvalidArgument"));
        }
        if let Some(view) = self.views.lock().unwrap_or_else(|e| e.into_inner()).get(id) {
            return Ok(view);
        }
        // Resolve and load outside the map lock. Fresh IDs are admitted only
        // by reserve(), never invented by a request for a nonexistent path.
        let path = if id == self.initial && self.initial_path.exists() {
            self.initial_path.clone()
        } else {
            session::find(&self.sessions, id).ok_or(Error::new("UnknownSession"))?
        };
        if session::id(&self.sessions, &path) != id {
            return Err(Error::new("UnknownSession"));
        }
        let (_, settings) = session::recorded(&path)?;
        if settings
            .as_ref()
            .is_some_and(|settings| settings.profile != self.cfg.name)
        {
            return Err(Error::new("SessionProfileMismatch"));
        }
        let mut cfg = turn::resume(&self.config_path, &path, None, true)?
            .ok_or(Error::new("UnknownSession"))?;
        if cfg.name != self.cfg.name {
            return Err(Error::new("SessionProfileMismatch"));
        }
        cfg.auto = self.cfg.auto;
        let view = Arc::new(Mutex::new(View::new(
            cfg,
            &self.config_path,
            &self.sessions,
            Some(&path),
            None,
            self.clock.clone(),
        )?));
        let (selected, evicted) = {
            let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = views.get(id) {
                return Ok(existing);
            }
            let evicted = views.insert(id.into(), view.clone())?;
            (view, evicted)
        };
        drop(evicted);
        Ok(selected)
    }
    fn reserve(&self, name: Option<String>) -> Result<String> {
        if name
            .as_deref()
            .is_some_and(|name| !crate::text::valid_label(name))
        {
            return Err(Error::new("InvalidName"));
        }
        loop {
            let view = View::new(
                self.cfg.clone(),
                &self.config_path,
                &self.sessions,
                None,
                name.clone(),
                self.clock.clone(),
            )?;
            let id = view.id();
            let view = Arc::new(Mutex::new(view));
            let evicted = {
                let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
                // session::fresh checks disk, not other uncreated reservations.
                if views.entries.contains_key(&id) {
                    continue;
                }
                views.insert(id.clone(), view)?
            };
            drop(evicted);
            return Ok(id);
        }
    }
    fn navigation(&self, command: Command) -> Result<String> {
        match command.name {
            "new" => self.reserve(command.arg),
            "session" => {
                let id = command.arg.ok_or(Error::new("InvalidArgument"))?;
                let view = self.view(&id)?;
                let id = view.lock().unwrap_or_else(|e| e.into_inner()).id();
                Ok(id)
            }
            _ => Err(Error::new("UnknownCommand")),
        }
    }
    fn landing(&self) -> Result<String> {
        match self.view(&self.initial) {
            Ok(_) => Ok(page(&self.initial)),
            Err(error) if error.name() == "UnknownSession" => Ok(page(&self.reserve(None)?)),
            Err(error) => Err(error),
        }
    }
    fn tick(&self) {
        let ids: Vec<_> = self
            .views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .keys()
            .cloned()
            .collect();
        for id in ids {
            // Pin only the adapter being polled, never the entire cache.
            let view = self
                .views
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entries
                .get(&id)
                .map(|(view, _)| view.clone());
            let Some(view) = view else {
                continue;
            };
            // Never wait for another session's HTTP operation while ticking.
            let Ok(mut state) = view.try_lock() else {
                continue;
            };
            state.applied();
            state.follow();
            if !state.busy && Arc::strong_count(&view) == 2 {
                // Map + this tick only: neither a browser stream/request nor
                // accepted work needs an attachment. The listener stays up;
                // a later request opens/autostarts the authority lazily.
                state.detach();
            }
        }
    }
    /// Consume the endpoint acquired before any session-setting mutations.
    /// Print only the private link's pathname, never its secret or URL.
    pub fn run(self, local: Local) -> Result<()> {
        let _signals = cancel::Signals::install()?;
        local.announce(&mut std::io::stderr())?;
        self.listen(local, &cancel::CANCELLED)
    }
    /// Private same-user backend for a same-host authenticated TLS proxy.
    /// CLI must require --socket and --origin together, excluding --bind/port.
    /// Host and Origin must be forwarded unchanged by the proxy.
    pub fn run_socket(self, private: Private) -> Result<()> {
        let Private { backend, access } = private;
        let listener = http::Listener::Unix(backend.listener.try_clone()?);
        let _signals = cancel::Signals::install()?;
        writeln!(std::io::stderr(), "lh: private HTTP backend")?;
        self.listen_backend(listener, access, &cancel::CANCELLED)
    }
    fn listen(self, local: Local, stop: &std::sync::atomic::AtomicBool) -> Result<()> {
        let Local {
            bound,
            host,
            capability,
            link: _link,
        } = local;
        let listener = http::Listener::Local {
            ipv4: bound.ipv4,
            ipv6: bound.ipv6,
            ipv6_first: false,
        };
        self.listen_backend(listener, Access::Local { capability, host }, stop)
    }
    fn listen_backend(
        self,
        listener: http::Listener,
        access: Access,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<()> {
        let server = Arc::new(self);
        let answering = server.clone();
        let access = Arc::new(access);
        let checking = access.clone();
        let gate: Arc<http::Gate> = Arc::new(move |request| authorize(&checking, request));
        let handle: Arc<http::Handler> = Arc::new(move |request, stream| {
            let _ = route(&answering, &access, request, stream);
        });
        http::listen(listener, stop, handle, gate, &|| server.tick())
    }
}
fn local_bind(bind: SocketAddr) -> Result<()> {
    if bind.ip() != std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
        && bind.ip() != std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
    {
        return Err(Error::new("NonLoopbackBind"));
    }
    // Browsers erase HTTP's default :80 from Host. The required explicit
    // port must not become an exception to exact authority validation.
    if bind.port() == 80 {
        return Err(Error::new("InvalidArgument"));
    }
    Ok(())
}
fn web_id(id: &str) -> bool {
    session::valid_id(id)
        && id.split('/').all(|part| {
            part.len() <= 64
                && !part.starts_with('.')
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
}
fn page(id: &str) -> String {
    format!("/s/{id}/")
}
/// No decoding or normalization: IDs are plain path components, including
/// PARENT/CHILD IDs. Page paths end in /; actions split from the right.
fn selected(path: &str) -> Result<(&str, &str)> {
    let rest = path.strip_prefix("/s/").ok_or(Error::new("NotFound"))?;
    let last = rest.rsplit_once('/').ok_or(Error::new("NotFound"))?;
    let (id, action) = if let Some(id) = rest.strip_suffix('/') {
        (id, "")
    } else if matches!(
        last.1,
        "events" | "sessions" | "prompt" | "answer" | "cancel"
    ) {
        last
    } else if let Some((id, _)) = rest
        .rsplit_once("/artifact/")
        .filter(|(_, file)| !file.contains('/'))
    {
        (id, &rest[id.len() + 1..])
    } else {
        last
    };
    if !web_id(id) {
        return Err(Error::new("InvalidArgument"));
    }
    Ok((id, action))
}

/// Everything the routes share. One lock: a turn is one at a time, and what
/// it leaves behind is small.
struct View {
    cfg: Config,
    config_path: PathBuf,
    sessions: PathBuf,
    path: PathBuf,
    name: Option<String>,
    /// The settings this server last read or wrote, so it writes only what
    /// changed; another view's changes in the log stay.
    settled: Option<Settings>,
    /// The launcher the session's commands run through: taken from the log
    /// and never changed here, since an editor belongs to a terminal.
    launcher: Option<crate::executor::Argv>,
    /// Log bytes this server is current with: a turn never answers what the
    /// user did not see. Another view's records advance it only as a client
    /// reads them; a write of this server's own, as it makes it.
    seen: Option<u64>,
    /// The log, as far as this server has read it: another view of the
    /// session's settings are taken from here.
    tail: Option<session::Tail>,
    /// The log could not be read. Noted once; listener ticks retry it.
    lost: bool,
    /// Attached lazily and released when idle without pinned HTTP requests
    /// or streams. Detaching never owns/stops accepted execution.
    client: Option<Client>,
    /// The approvals the authority holds, whole: every client reads them
    /// from here, so one that joined late knows what waits.
    pending: BTreeMap<(u64, u64), Question>,
    /// Warnings the authority published. Memory only, and bounded: a warning
    /// may echo what the provider said, which no file of the session holds.
    warnings: Vec<(u64, String)>,
    /// What one of this server's own `/` commands said, for the clients that
    /// read after it. A note is transient, so it is bounded and numbered.
    notes: Vec<(u64, String)>,
    /// The number of the newest note.
    said: u64,
    /// The streams a browser holds open on this view. An input whose origin
    /// is gone is only claimed while one is reading.
    streams: usize,
    /// Messages the bounded replay leaves out of a fresh view.
    skipped: usize,
    /// Runtime-owned until the client that received the frame acknowledges
    /// it; then the authority may forget the text.
    returned: BTreeMap<u64, Returned>,
    run: Option<u64>,
    busy: bool,
    /// The run that ended last and what it reported, when the log holds no
    /// `Done` for it: a refusal or an unwind before the turn began.
    failure: Option<Failure>,
    /// The run whose failure this server already reported to its own stderr.
    failed: Option<u64>,
    clock: Clock,
}
impl View {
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
        let mut server = Self {
            cfg,
            config_path: config_path.to_owned(),
            sessions: sessions.to_owned(),
            path: PathBuf::new(),
            name,
            settled: None,
            launcher: None,
            // A session with no log is followed from zero, as the terminal
            // UI follows one it just made: the guard stays on.
            seen: Some(0),
            tail: None,
            lost: false,
            client: None,
            pending: BTreeMap::new(),
            warnings: Vec::new(),
            notes: Vec::new(),
            said: 0,
            streams: 0,
            skipped: 0,
            returned: BTreeMap::new(),
            run: None,
            busy: false,
            failure: None,
            failed: None,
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
                // A client that reads the session again from its start is
                // told what the bounded replay leaves out.
                server.skipped = history.skipped;
                drop(records);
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
    fn detach(&mut self) {
        // Drop without ACK: the runtime re-orphans anything not delivered.
        self.client = None;
        self.returned.clear();
    }
    /// A client took every returned input through `sequence`: the authority
    /// may forget the text. Only a written frame acknowledges: a link that
    /// dropped before it was written re-reads it.
    fn acknowledge_returned(&mut self, through: u64) {
        let Some(client) = &self.client else {
            return;
        };
        if through > 0 && client.acknowledge(through).is_ok() {
            self.returned.retain(|sequence, _| *sequence > through);
        }
    }
    fn connected(&mut self) -> Result<()> {
        if self.client.is_none() {
            self.attach()?;
        }
        Ok(())
    }
    fn attach(&mut self) -> Result<()> {
        let client = Client::open(
            &self.cfg,
            &self.path,
            &self.sessions,
            self.seen,
            self.name.as_deref(),
            self.clock.clone(),
        )?;
        self.client = Some(client);
        self.pending.clear();
        self.run = None;
        self.busy = false;
        self.applied();
        self.settle()?;
        Ok(())
    }
    /// The id of the session it serves.
    fn id(&self) -> String {
        session::id(&self.sessions, &self.path)
    }
    /// Say what a command did, where a client that reads after it sees it.
    /// A note is not durable, so it is bounded, and every client holds its
    /// own place in the ones this server has said.
    fn note(&mut self, content: &str) {
        self.said += 1;
        self.notes.push((self.said, content.into()));
        while self.notes.len() > NOTE_COUNT {
            self.notes.remove(0);
        }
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
    /// Take the settings another view of the session recorded. A client
    /// reads the records themselves; what no file says is here.
    fn follow(&mut self) {
        if self.seen == Some(0) && !self.path.exists() {
            return;
        }
        if self.busy {
            return;
        }
        let Some(tail) = &mut self.tail else {
            return;
        };
        let settings = match tail.read() {
            Ok(Some(appended)) => appended.settings,
            // The log no longer goes on from what this server read, or it
            // began again: read it whole for the settings. Each client
            // notices the rewrite itself and reads the session again from
            // the tail that reading keeps.
            Ok(None) | Err(_) => return self.reread(),
        };
        self.lost = false;
        if let Some(settings) = settings {
            self.take_settings(settings);
        }
    }
    /// Read the log whole again, for what only it says: the settings another
    /// view recorded, and the messages a fresh client is told are left out.
    fn reread(&mut self) {
        let (history, tail) = match session::follow(&self.path, &cancel::CANCELLED) {
            Ok(read) => read,
            Err(_) => {
                if !self.lost {
                    self.lost = true;
                    self.note("the log can no longer be followed");
                }
                return;
            }
        };
        self.lost = false;
        if self.seen.is_some_and(|seen| seen > tail.bytes()) {
            self.seen = Some(0);
        }
        self.skipped = history.skipped;
        self.tail = Some(tail);
        if let Some(settings) = history.settings {
            self.take_settings(settings);
        }
    }
    /// The settings this server records: its name, profile, effort, and the
    /// launcher the session runs through, which this server never changes.
    fn settings(&self) -> Settings {
        Settings {
            name: self.name.clone(),
            profile: self.cfg.name.clone(),
            effort: self.cfg.effort,
            environment: self.launcher.clone(),
        }
    }
    /// Take the settings another view of the session recorded: its name,
    /// profile, and effort. One this server cannot take is noted, and its own
    /// kept, but not recorded: the user did not change it here.
    fn take_settings(&mut self, settings: Settings) {
        if self.settled.as_ref() == Some(&settings) {
            return;
        }
        self.launcher.clone_from(&settings.environment);
        if settings.name != self.name {
            self.name = settings.name.clone();
            let note = match &self.name {
                Some(name) => format!("name {name}"),
                None => "name cleared".into(),
            };
            self.note(&note);
        }
        if settings.profile != self.cfg.name || settings.effort != self.cfg.effort {
            let next = Config::load(&self.config_path, Some(&settings.profile))
                .and_then(|cfg| turn::continued(cfg, settings.effort));
            match next {
                Ok(mut next) => {
                    next.auto = self.cfg.auto;
                    let notes = [
                        (next.name != self.cfg.name).then(|| format!("profile {}", next.name)),
                        (next.effort != self.cfg.effort).then(|| {
                            let effort = next.effort.unwrap_or(Effort::Default);
                            format!("effort {}", effort.label())
                        }),
                    ];
                    self.cfg = next;
                    for note in notes.into_iter().flatten() {
                        self.note(&note);
                    }
                }
                Err(error) => {
                    let (profile, name) = (&settings.profile, error.name());
                    self.note(&format!("profile {profile} not followed: {name}"));
                }
            }
        }
        self.settled = Some(self.settings());
    }
    /// Answer `text` in a turn; while one runs it waits for the turn's next
    /// pause, as a prompt typed in the terminal UI does.
    fn send(&mut self, text: String, target: &Observed) -> Result<Receipt> {
        self.connected()?;
        self.applied();
        self.follow();
        let client = self
            .client
            .as_mut()
            .ok_or(Error::new("RuntimeUnavailable"))?;
        client.configure(&self.cfg)?;
        let receipt =
            client.submit_target(&text, Some(target.seen), &target.incarnation, target.run)?;
        self.run = Some(receipt.run);
        self.busy = true;
        if receipt.queued {
            let first = text.lines().next().unwrap_or("");
            self.note(&format!("queued: {first}"));
        }
        Ok(receipt)
    }
    fn check_target(&self, target: &Observed) -> Result<()> {
        let client = self
            .client
            .as_ref()
            .ok_or(Error::new("RuntimeUnavailable"))?;
        if client.incarnation != target.incarnation {
            return Err(Error::new("RuntimeIncarnation"));
        }
        if client.current_run() != target.run {
            return Err(Error::new("RuntimeChanged"));
        }
        Ok(())
    }
    fn start(&mut self, task: Task, target: &Observed) -> Result<()> {
        self.connected()?;
        self.applied();
        self.follow();
        // This View's mutex excludes all other polls of its Client. Check
        // the caller's observation after polling, then start without another
        // poll. Non-queuing owner admission atomically rejects a racing run.
        self.check_target(target)?;
        let client = self
            .client
            .as_mut()
            .ok_or(Error::new("RuntimeUnavailable"))?;
        client.configure(&self.cfg)?;
        let receipt = client.start(task, Some(target.seen))?;
        self.run = Some(receipt.run);
        self.busy = true;
        Ok(())
    }
    /// Poll the common authority without retaining an execution owner. Its
    /// callbacks never wait on HTTP clients; SSE keeps this view's replay.
    fn applied(&mut self) {
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let status = match client.status(self.streams > 0) {
            Ok(status) => status,
            Err(error) if error.name() == "RuntimeQuestionLimit" => {
                // Keep exact pending targets until a complete read snapshot
                // fits. This is not transport loss or an action retry.
                return;
            }
            Err(_) => {
                self.note("RuntimeDisconnected; accepted work may still be running");
                self.pending.clear();
                self.busy = false;
                self.run = None;
                // Transport loss is not an observed idle authority. Keep
                // the last actual target until a successful attach.
                self.detach();
                return;
            }
        };
        for (sequence, content) in status.warnings {
            self.warnings.push((sequence, content));
        }
        while self.warnings.len() > WARNING_COUNT {
            self.warnings.remove(0);
        }
        // The whole pending set every time: a client that joined late reads
        // what waits, and one that answered elsewhere reads the removal.
        let (_, _) = Question::replace(&mut self.pending, status.questions);
        for returned in status.returned {
            self.returned.insert(returned.sequence, returned);
        }
        self.run = status.busy;
        self.busy = self.run.is_some();
        self.failure = status.failure;
        if let Some(failure) = &self.failure
            && self.failed != Some(failure.run)
        {
            // The one thing no file of the session may hold: the words a
            // refusal or an unwind carried.
            self.failed = Some(failure.run);
            match &failure.error {
                Some(error) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "lh: turn failed: {}",
                        crate::text::escape(error, &[])
                    );
                }
                None => {
                    let _ = writeln!(std::io::stderr(), "lh: turn failed");
                }
            }
        }
        if !self.busy
            && let Err(error) = self.settle()
        {
            self.note(&format!("{} not recorded", error.name()));
        }
    }
    /// Run a `/` command; true when the client must read the session again.
    fn command(&mut self, command: Command) -> Result<bool> {
        let (_, run) = COMMANDS
            .iter()
            .find(|(name, _)| *name == command.name)
            .ok_or(Error::new("UnknownCommand"))?;
        match run {
            CommandAction::Apply(run) => run(self, command.arg),
            CommandAction::New | CommandAction::Session | CommandAction::Compact => {
                Err(Error::new("UnsupportedCommand"))
            }
        }
    }
    /// Record the settings the client changed, where they differ from the
    /// ones this server last read or wrote. A session that does not exist yet
    /// keeps them for its first turn.
    fn settle(&mut self) -> Result<()> {
        let settings = self.settings();
        if self.settled.as_ref() == Some(&settings) {
            return Ok(());
        }
        if self.busy {
            // The authority, not this HTTP adapter, must retain accepted
            // changes after a page, cache entry, or listener disappears.
            let client = self
                .client
                .as_ref()
                .ok_or(Error::new("RuntimeUnavailable"))?;
            client.settle(self.settled.as_ref(), &settings, None)?;
            self.settled = Some(settings);
            return Ok(());
        }
        if !self.path.exists() {
            return Ok(());
        }
        let written = session::settle(
            &self.path,
            self.settled.as_ref(),
            &settings,
            None,
            &cancel::CANCELLED,
        )?;
        self.settled = Some(settings);
        self.wrote(written);
        Ok(())
    }
    /// Send from `cfg` from now on. What the model sees is recorded when the
    /// session exists, so the next request carries it.
    fn adopt(&mut self, mut cfg: Config) -> Result<()> {
        cfg.auto = self.cfg.auto;
        self.follow();
        if self.busy {
            let settings = Settings {
                name: self.name.clone(),
                profile: cfg.name.clone(),
                effort: cfg.effort,
                environment: self.launcher.clone(),
            };
            let client = self
                .client
                .as_ref()
                .ok_or(Error::new("RuntimeUnavailable"))?;
            client.settle(self.settled.as_ref(), &settings, cfg.effort)?;
            self.settled = Some(settings);
            self.cfg = cfg;
            let effort = self.cfg.effort.unwrap_or(Effort::Default);
            self.note(&format!(
                "effort {}; applies after accepted work",
                effort.label()
            ));
            return Ok(());
        }
        let change = if self.path.exists() {
            let mut session = session::Session::existing(&self.path)?;
            session.load(&cancel::CANCELLED)?;
            let start = session.bytes();
            if self.seen != Some(start) {
                return Err(Error::new("SessionChanged"));
            }
            let change = turn::note(&cfg, &session.history, &self.path);
            let settings = Settings {
                name: self.name.clone(),
                profile: cfg.name.clone(),
                effort: cfg.effort,
                environment: self.launcher.clone(),
            };
            if session.history.settings.as_ref() != Some(&settings) {
                session.append(Record::Settings(settings))?;
            }
            let frame = turn::frame(&cfg, &session.history.messages);
            session.frame(frame)?;
            self.wrote(start..session.bytes());
            self.settled = session.history.settings.clone();
            change
        } else {
            None
        };
        let effort = cfg.effort.unwrap_or(Effort::Default);
        let label = format!("effort {}", effort.label());
        self.cfg = cfg;
        match change {
            Some(change) => self.note(&format!("{label}; {change}")),
            None => self.note(&label),
        }
        Ok(())
    }
    /// Drop the last `count` prompts, as `/rewind` does. The terminal UI then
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
        self.note(&format!("dropped {}: {first}", prompts(count)));
        Ok(())
    }
}
/// `/help`: the grammar, as the terminal UI shows it.
fn help(serve: &mut View, _: Option<String>) -> Result<bool> {
    serve.note(command::HELP);
    Ok(false)
}
/// `/q` quits the terminal UI. The server stops with Ctrl-C in its terminal.
fn quit(_: &mut View, _: Option<String>) -> Result<bool> {
    Err(Error::new("UnsupportedCommand"))
}
/// `/remove` deletes a session; the terminal UI owns that. A page is bound to
/// its session's id, and deleting it under the other pages of a shared
/// session is not one viewer's call.
fn remove(_: &mut View, _: Option<String>) -> Result<bool> {
    Err(Error::new("UnsupportedCommand"))
}
/// `/name [TEXT]`: name this session, or clear the name.
fn name(serve: &mut View, name: Option<String>) -> Result<bool> {
    if name
        .as_deref()
        .is_some_and(|name| !crate::text::valid_label(name))
    {
        return Err(Error::new("InvalidName"));
    }
    let note = match name.as_deref() {
        Some(name) => format!("name {name}"),
        None => "name cleared".into(),
    };
    let previous = std::mem::replace(&mut serve.name, name);
    if let Err(error) = serve.settle() {
        serve.name = previous;
        return Err(error);
    }
    if !serve.busy && !serve.path.exists() {
        serve.detach();
    }
    serve.note(&note);
    Ok(true)
}
/// The browser cannot select a profile; choose it when starting the server.
fn profile(_: &mut View, _: Option<String>) -> Result<bool> {
    Err(Error::new("UnsupportedCommand"))
}
/// `/environment`: the launcher is edited in `$EDITOR`, which the terminal
/// lh runs in has and a browser does not.
fn environment(_: &mut View, _: Option<String>) -> Result<bool> {
    Err(Error::new("EditorUnavailable"))
}
/// `/effort [VALUE]`: set the reasoning effort.
fn effort(serve: &mut View, value: Option<String>) -> Result<bool> {
    let value = value.ok_or(Error::new("InvalidArgument"))?;
    let mut next = serve.cfg.clone();
    next.set_effort(Effort::parse(&value).ok_or(Error::new("InvalidEffort"))?)?;
    serve.adopt(next)?;
    Ok(true)
}
/// `/rewind [N]`: drop the last N prompts.
fn rewind(serve: &mut View, count: Option<String>) -> Result<bool> {
    serve.idle()?;
    let count = match count {
        Some(count) => count.parse().map_err(|_| Error::new("InvalidArgument"))?,
        None => 1,
    };
    serve.rewind(count)?;
    Ok(true)
}
/// `N prompts`, or one.
fn prompts(count: usize) -> String {
    match count {
        1 => "1 prompt".into(),
        count => format!("{count} prompts"),
    }
}

#[derive(Clone)]
enum Access {
    Local {
        capability: Arc<local::Capability>,
        host: String,
    },
    Proxy {
        origin: String,
        host: String,
    },
}
impl Access {
    #[cfg(test)]
    fn local() -> Self {
        Self::Local {
            capability: Arc::new(local::Capability::new().unwrap()),
            host: "lh-fixture.localhost:8790".into(),
        }
    }
    fn host(&self) -> &str {
        match self {
            Self::Local { host, .. } | Self::Proxy { host, .. } => host,
        }
    }
    fn proxy(origin: &str) -> Result<Self> {
        let url = crate::http::Url::parse(origin).map_err(|_| Error::new("InvalidOrigin"))?;
        if url.scheme != "https"
            || url.path != "/"
            || url.query.is_some()
            || origin != format!("https://{}", url.authority())
        {
            return Err(Error::new("InvalidOrigin"));
        }
        Ok(Self::Proxy {
            origin: origin.into(),
            host: url.authority(),
        })
    }
}

/// Only static shells are public. A header-bearing root request is the
/// authenticated bootstrap, not a second login endpoint. No view lookup,
/// body decoding, or cache admission precedes this default-protected gate.
fn public_page(request: &http::Request) -> bool {
    request.method == "GET"
        && (request.path() == "/"
            || selected(request.path()).is_ok_and(|(_, action)| action.is_empty()))
}
fn authorize(access: &Access, request: &http::Request) -> Result<()> {
    guard_authority(access, request)?;
    if let Access::Local { capability, .. } = access {
        let has_authorization = request
            .headers
            .iter()
            .any(|(key, _)| key == "authorization");
        if (!public_page(request) || has_authorization)
            && !capability.accepts(request.header("authorization"))
        {
            return Err(Error::new("Unauthorized"));
        }
    }
    content_type(request)
}
fn client(stream: &mut Stream, access: &Access) -> Result<()> {
    let script = CLIENT
        .split_once("<script>")
        .and_then(|(_, rest)| rest.split_once("</script>"))
        .expect("the static client has one inline script")
        .0;
    let html = match access {
        Access::Local { .. } => CLIENT.to_owned(),
        Access::Proxy { .. } => CLIENT.replace(
            "name=\"lh-access\" content=\"capability\"",
            "name=\"lh-access\" content=\"proxy\"",
        ),
    };
    http::html(stream, &html, script)
}

/// Navigation omits Origin, but every supplied Origin is exact on every
/// route. Mutations require it. Fresh local hosts and configured proxy hosts
/// are never interchangeable; no alias or old-origin redirect is accepted.
#[cfg(test)]
fn guard(request: &http::Request) -> Result<()> {
    let access = Access::local();
    guard_for(&access, request)
}
#[cfg(test)]
fn guard_for(access: &Access, request: &http::Request) -> Result<()> {
    guard_authority(access, request)?;
    content_type(request)
}
fn guard_authority(access: &Access, request: &http::Request) -> Result<()> {
    for name in ["host", "origin", "sec-fetch-site", "content-type"] {
        if request
            .headers
            .iter()
            .filter(|(key, _)| key == name)
            .count()
            > 1
        {
            return Err(Error::new("InvalidRequest"));
        }
    }
    let host = request.header("host").ok_or(Error::new("InvalidHost"))?;
    if host != access.host() {
        return Err(Error::new("InvalidHost"));
    }
    let expected_origin = match access {
        Access::Local { host: expected, .. } => {
            format!("http://{expected}")
        }
        Access::Proxy { origin, .. } => origin.clone(),
    };
    match request.header("origin") {
        Some(origin) if origin != expected_origin => return Err(Error::new("InvalidOrigin")),
        None if request.method == "POST" => {
            return Err(Error::new("InvalidOrigin"));
        }
        _ => {}
    }
    if let Some(site) = request.header("sec-fetch-site") {
        let landing = request.method == "GET"
            && (request.path() == "/"
                || (request.path().starts_with("/s/") && request.path().ends_with('/')));
        let navigation = request.method == "GET" && site == "none";
        if site != "same-origin"
            && !navigation
            && !(landing && matches!(site, "cross-site" | "same-site"))
        {
            return Err(Error::new("InvalidOrigin"));
        }
    }
    Ok(())
}
fn content_type(request: &http::Request) -> Result<()> {
    if request.method == "POST" {
        let kind = request
            .header("content-type")
            .map(|value| value.split(';').next().unwrap_or("").trim());
        if !kind.is_some_and(|kind| kind.eq_ignore_ascii_case("application/json")) {
            return Err(Error::new("InvalidContentType"));
        }
    }
    Ok(())
}
/// A JSON body, after the request guard checked its content type.
fn body<T: serde::de::DeserializeOwned>(request: &http::Request) -> Result<T> {
    json::parse(&request.body)
}
/// What `POST /prompt` carries.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    text: String,
    target: Option<Observed>,
}
impl Asked {
    /// Validate before looking up/admitting a cached adapter. Local commands
    /// stay lazy; requests that accept work require an actual observation.
    fn command(&self) -> Result<Option<Command>> {
        if !crate::text::valid(&self.text, PROMPT_LIMIT) {
            return Err(Error::new("InvalidPrompt"));
        }
        if let Some(target) = &self.target {
            target.validate()?;
        }
        let command = self
            .text
            .strip_prefix('/')
            .map(command::parse)
            .transpose()?;
        if (command.is_none()
            || command
                .as_ref()
                .is_some_and(|command| matches!(command.name, "compact" | "rewind")))
            && self.target.is_none()
        {
            return Err(Error::new("InvalidArgument"));
        }
        Ok(command)
    }
}
/// An observed idle runtime is distinct from an unknown/missing target.
/// Required `run` is null for idle; required `seen` is the log boundary
/// that browser observed, never replaced with this adapter's newer cutoff.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Observed {
    incarnation: String,
    #[serde(deserialize_with = "observed_run")]
    run: Option<u64>,
    seen: u64,
}
fn observed_run<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<u64>, D::Error> {
    Option::<u64>::deserialize(input)
}
impl Observed {
    fn validate(&self) -> Result<()> {
        if !crate::text::valid(&self.incarnation, 128) || self.run == Some(0) {
            return Err(Error::new("InvalidArgument"));
        }
        Ok(())
    }
}
/// What `POST /answer` carries.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    incarnation: String,
    run: u64,
    id: u64,
    choice: Choice,
}
impl Answer {
    fn validate(&self) -> Result<()> {
        Target {
            incarnation: self.incarnation.clone(),
            run: self.run,
        }
        .validate()?;
        if self.id == 0 {
            return Err(Error::new("InvalidArgument"));
        }
        Ok(())
    }
}
/// What `POST /cancel` carries. Neither endpoint ever substitutes the
/// currently running turn for a missing or stale target.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    incarnation: String,
    run: u64,
}
impl Target {
    fn validate(&self) -> Result<()> {
        if !crate::text::valid(&self.incarnation, 128) || self.run == 0 {
            return Err(Error::new("InvalidArgument"));
        }
        Ok(())
    }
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
fn route(
    server: &Serve,
    access: &Access,
    request: http::Request,
    mut stream: Stream,
) -> Result<()> {
    let result = (|| -> Result<()> {
        authorize(access, &request)?;
        let (method, path) = (request.method.as_str(), request.path());
        match (method, path) {
            ("GET", "/") => {
                return match access {
                    Access::Proxy { .. } => http::redirect(&mut stream, &server.landing()?),
                    Access::Local { .. } if request.header("authorization").is_some() => {
                        http::json(&mut stream, 200, &json!({"navigate": server.landing()?}))
                    }
                    Access::Local { .. } => client(&mut stream, access),
                };
            }
            ("GET", "/commands") => return commands(&mut stream),
            (_, "/" | "/commands") => return Err(Error::new("MethodNotAllowed")),
            _ => {}
        }
        let (id, action) = selected(path)?;
        if method == "GET" && action.is_empty() {
            return client(&mut stream, access);
        }
        // Parse every mutation before cache admission/eviction or runtime
        // attachment. Missing or malformed exact targets have no effects.
        match (method, action) {
            ("POST", "prompt") => {
                let asked: Asked = body(&request)?;
                let command = asked.command()?;
                let view = server.view(id)?;
                prompt(server, &view, asked, command, &mut stream)
            }
            ("POST", "answer") => {
                let answer: Answer = body(&request)?;
                answer.validate()?;
                let view = server.view(id)?;
                answer_request(&view, answer, &mut stream)
            }
            ("POST", "cancel") => {
                let target: Target = body(&request)?;
                target.validate()?;
                let view = server.view(id)?;
                cancel(&view, target, &mut stream)
            }
            (_, "" | "events" | "sessions") if method != "GET" => {
                Err(Error::new("MethodNotAllowed"))
            }
            (_, "prompt" | "answer" | "cancel") => Err(Error::new("MethodNotAllowed")),
            _ => {
                let view = server.view(id)?;
                match (method, action) {
                    ("GET", "events") => events(&view, &request, &mut stream),
                    ("GET", "sessions") => sessions(&view, &mut stream),
                    ("GET", name) if name.starts_with("artifact/") => {
                        artifact(&view, &name["artifact/".len()..], &mut stream)
                    }
                    _ => Err(Error::new("NotFound")),
                }
            }
        }
    })();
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
/// Where one browser connection has read the session: the runtime that wrote
/// it, the log's length, and how far into the live file of the run it read.
/// It is the stream's id and the `?from=` a reconnecting page sends back, and
/// nothing else: a client reads the session itself, at no cost to anyone.
#[derive(Clone, Default, PartialEq, Eq)]
struct Cursor {
    incarnation: String,
    log: u64,
    run: u64,
    live: u64,
}
impl Cursor {
    /// `None` and "0" open the stream afresh; anything else must be exactly
    /// what this server writes, so a stale or a forged cursor is refused
    /// rather than served as another place in the session.
    fn parse(value: Option<&str>) -> Result<Self> {
        let Some(value) = value.filter(|value| !value.is_empty() && *value != "0") else {
            return Ok(Self::default());
        };
        let mut parts = value.split(':');
        let (Some(incarnation), Some(log), Some(run), Some(live), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(Error::new("InvalidArgument"));
        };
        let number = |text: &str| -> Result<u64> {
            if text.is_empty() || text.len() > 20 || !text.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Error::new("InvalidArgument"));
            }
            text.parse().map_err(|_| Error::new("InvalidArgument"))
        };
        if incarnation.len() != 43
            || !incarnation
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(Error::new("InvalidArgument"));
        }
        Ok(Self {
            incarnation: incarnation.into(),
            log: number(log)?,
            run: number(run)?,
            live: number(live)?,
        })
    }
    fn id(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.incarnation, self.log, self.run, self.live
        )
    }
}
/// One SSE frame: the event, and the cursor that resumes after it. A frame
/// without one is part of a snapshot: a client that breaks off inside one
/// reconnects at the cursor it had and reads the session again.
fn frame(id: Option<&str>, event: &Event) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(id) = id {
        bytes.extend_from_slice(format!("id: {id}\n").as_bytes());
    }
    bytes.extend_from_slice(b"data: ");
    bytes.extend_from_slice(&serde_json::to_vec(event)?);
    bytes.extend_from_slice(b"\n\n");
    Ok(bytes)
}
/// One browser that holds the view open. A stream is what makes the view a
/// live recipient, and what keeps the listener from detaching while it reads.
struct Pinned(Arc<Mutex<View>>);
impl Pinned {
    fn hold(serve: &Arc<Mutex<View>>) -> Self {
        serve
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .streams += 1;
        Self(serve.clone())
    }
}
impl Drop for Pinned {
    fn drop(&mut self) {
        let mut view = self.0.lock().unwrap_or_else(|error| error.into_inner());
        view.streams = view.streams.saturating_sub(1);
    }
}
/// The log's records through `end`, or to its end, each frame carrying the
/// cursor that resumes after it. `None` when the log no longer goes on from
/// what this client read.
fn records(
    tail: &mut session::Tail,
    end: Option<u64>,
    cursor: &mut Cursor,
    seen: &mut Option<u64>,
    out: &mut Vec<Vec<u8>>,
) -> Result<Option<Option<Settings>>> {
    let appended = match end {
        // The records before a line are the ones already read.
        Some(end) if end <= tail.bytes() => return Ok(Some(None)),
        Some(end) => tail.read_through(end)?,
        None => tail.read()?,
    };
    let Some(appended) = appended else {
        return Ok(None);
    };
    for (end, record) in appended.records {
        cursor.log = end;
        *seen = Some(seen.unwrap_or(0).max(end));
        out.push(frame(Some(&cursor.id()), &Event::Record(record))?);
    }
    Ok(Some(appended.settings))
}
/// One browser connection's own reading of the session: its place in the log,
/// its live file, and what it has already been told. Nothing here is shared,
/// so two devices each continue from where each of them stopped.
struct Reading {
    cursor: Cursor,
    tail: Option<session::Tail>,
    live: Option<session::Reader>,
    /// The live file this reader has open, which the next run replaces.
    file: Option<String>,
    questions: BTreeMap<(u64, u64), Question>,
    warned: u64,
    said: u64,
    returned: u64,
    control: Option<(String, Option<u64>)>,
    /// The run whose failure this connection has been told about.
    failed: Option<u64>,
    /// The run whose live file this connection read to its end.
    ended: Option<u64>,
    /// Inputs whose frame was built, and the one whose write is confirmed.
    ack: Option<u64>,
    done: Option<u64>,
}
impl Reading {
    fn new(cursor: Cursor) -> Self {
        Self {
            cursor,
            tail: None,
            live: None,
            file: None,
            questions: BTreeMap::new(),
            warned: 0,
            said: 0,
            returned: 0,
            control: None,
            failed: None,
            ended: None,
            ack: None,
            done: None,
        }
    }
    /// The frames just built reached the client: the inputs they carried may
    /// be acknowledged now, and not before.
    fn written(&mut self) {
        if self.ack.is_some() {
            self.done = self.ack.take();
        }
    }
}
impl View {
    /// What one browser connection reads next: the session again from its
    /// bounded tail, or the records and live lines it has not read, and then
    /// the little that no file of the session holds. Each frame carries the
    /// cursor that resumes after it.
    fn reading(&mut self, reading: &mut Reading) -> Result<Vec<Vec<u8>>> {
        if let Some(through) = reading.done.take() {
            self.acknowledge_returned(through);
        }
        let Some(incarnation) = self
            .client
            .as_ref()
            .map(|client| client.incarnation.clone())
        else {
            return Ok(Vec::new());
        };
        // A page that opens the stream afresh has nothing to clear. Another
        // runtime wrote what this client read: the log is the same file, but
        // the live file of a run is not, so only that part starts over.
        // The authority and run this client may control, before the records
        // that belong to it: an admission is not a thing the log holds.
        let now = (incarnation.clone(), self.run);
        let mut out = Vec::new();
        if reading.control.is_some() && reading.control.as_ref() != Some(&now) {
            out.push(frame(
                Some(&reading.cursor.id()),
                &Event::Control {
                    incarnation: incarnation.clone(),
                    run: self.run,
                    seen: reading.cursor.log,
                },
            )?);
        }
        if reading.cursor.incarnation.is_empty() || reading.cursor.log == 0 {
            out.extend(self.snapshot(reading, &incarnation, false)?);
            // A client that joins mid-turn reads the session's tail and then
            // the part of the reply the turn has not recorded yet.
            out.extend(self.advance(reading, &incarnation)?);
        } else {
            // Another runtime wrote what this client read: the log is the
            // same file, but the live file of a run is not, so only that
            // part starts over.
            reading.cursor.incarnation = incarnation.clone();
            out.extend(self.advance(reading, &incarnation)?);
        }
        // The approvals this client has not been told about, then the ones
        // that went away: a browser shows a call and its resolution by id.
        let (resolved, added) = Question::replace(
            &mut reading.questions,
            self.pending.values().cloned().collect(),
        );
        for question in resolved {
            out.push(frame(None, &Event::Resolved { id: question.id })?);
        }
        for key in added {
            let question = self.pending[&key].clone();
            out.push(frame(
                None,
                &Event::Approval {
                    incarnation: incarnation.clone(),
                    run: question.run,
                    id: question.id,
                    tool_call_id: question.tool_call_id,
                    call: question.call,
                    why: question.why,
                    child: question.child,
                },
            )?);
        }
        // A refusal or an unwind before the turn's first record wrote no
        // `Done`, so the log cannot say how it ended: this is the only way
        // the client learns it, and only for the run it names.
        if let Some(failure) = &self.failure
            && !failure.recorded
            && reading.failed != Some(failure.run)
        {
            reading.failed = Some(failure.run);
            out.push(frame(
                None,
                &Event::Record(Record::Done {
                    outcome: failure.outcome,
                    error: failure.error.clone(),
                    detail: None,
                    at: None,
                    ms: 0,
                    at_ms: None,
                }),
            )?);
        }
        for (sequence, content) in &self.warnings {
            if *sequence > reading.warned {
                reading.warned = *sequence;
                out.push(frame(
                    None,
                    &Event::Warning {
                        content: content.clone(),
                    },
                )?);
            }
        }
        for (sequence, content) in &self.notes {
            if *sequence > reading.said {
                reading.said = *sequence;
                out.push(frame(
                    None,
                    &Event::Note {
                        content: content.clone(),
                    },
                )?);
            }
        }
        for (sequence, returned) in &self.returned {
            if *sequence > reading.returned {
                reading.returned = *sequence;
                reading.ack = Some(*sequence);
                out.push(frame(
                    None,
                    &Event::Returned {
                        incarnation: incarnation.clone(),
                        sequence: *sequence,
                        text: returned.text.clone(),
                    },
                )?);
            }
        }
        // The exact authority and run this client may control, at the log
        // length it has now read: never a permission grant.
        if reading.control.as_ref() != Some(&now) || !out.is_empty() {
            reading.control = Some(now);
            out.push(frame(
                Some(&reading.cursor.id()),
                &Event::Control {
                    incarnation,
                    run: self.run,
                    seen: reading.cursor.log,
                },
            )?);
        }
        Ok(out)
    }
    /// The records and the live lines this connection has not read. A log
    /// that no longer goes on from what it read sends it back to the bounded
    /// tail, and the frames before that point are dropped with it.
    fn advance(&mut self, reading: &mut Reading, incarnation: &str) -> Result<Vec<Vec<u8>>> {
        if reading.tail.is_none() {
            reading.tail = Some(session::Tail::new(&self.path, reading.cursor.log));
        }
        let mut tail = reading.tail.take().expect("a tail");
        let mut out = Vec::new();
        // The live file of the run the authority holds: what a turn reports
        // while it runs, which the log only holds once it ends. Each line
        // stands after the log its `at` names, so the two files read as one
        // order.
        let run = match (self.run, reading.file.is_some()) {
            (Some(run), _) if reading.ended != Some(run) => Some(run),
            // The run ended since the last read: what it wrote last is still
            // its own, up to the line that closes it.
            (None, true) => Some(reading.cursor.run),
            _ => None,
        };
        if let Some(run) = run {
            let name = format!("live-{incarnation}-{run}.jsonl");
            if reading.file.as_deref() != Some(name.as_str()) {
                reading.file = Some(name.clone());
                reading.live = None;
                reading.cursor.run = run;
                reading.cursor.live = 0;
            }
            if reading.live.is_none()
                && let Some(dir) = file::missing(file::Directory::open(&self.path))?
            {
                reading.live = session::Reader::open(&dir, &name)?;
            }
            if let Some(mut live) = reading.live.take() {
                for (offset, line) in live.read()?.unwrap_or_default() {
                    match records(
                        &mut tail,
                        Some(line.at),
                        &mut reading.cursor,
                        &mut self.seen,
                        &mut out,
                    )? {
                        Some(settings) => {
                            if let Some(settings) = settings {
                                self.take_settings(settings);
                            }
                        }
                        None => {
                            reading.live = Some(live);
                            return self.snapshot(reading, incarnation, true);
                        }
                    }
                    reading.cursor.live = offset;
                    if line.kind.ends() {
                        // The turn closed this file: the next run opens one.
                        reading.live = None;
                        reading.file = None;
                        reading.ended = Some(run);
                    }
                    if line.run != run {
                        continue;
                    }
                    if let Some(event) = turn::event(&line.kind, incarnation, run) {
                        out.push(frame(Some(&reading.cursor.id()), &event)?);
                    }
                }
                if reading.file.is_some() {
                    reading.live = Some(live);
                }
            }
        }
        match records(
            &mut tail,
            None,
            &mut reading.cursor,
            &mut self.seen,
            &mut out,
        )? {
            Some(settings) => {
                reading.tail = Some(tail);
                if let Some(settings) = settings {
                    self.take_settings(settings);
                }
            }
            // The log no longer goes on from what this client read, or a
            // session that has not begun: the reading starts over.
            None if tail.bytes() == 0 && reading.cursor.log == 0 => {
                reading.tail = Some(tail);
                return Ok(Vec::new());
            }
            None => return self.snapshot(reading, incarnation, true),
        }
        Ok(out)
    }
    /// Read the session again from the bounded tail a fresh view keeps: a
    /// client with no cursor, one this server did not write, and one whose
    /// log no longer goes on from what it had read. `reset` replaces what the
    /// client showed, so only a client that had a place is told to.
    fn snapshot(
        &mut self,
        reading: &mut Reading,
        incarnation: &str,
        reset: bool,
    ) -> Result<Vec<Vec<u8>>> {
        reading.cursor = Cursor {
            incarnation: incarnation.into(),
            ..Cursor::default()
        };
        reading.live = None;
        reading.file = None;
        if reset {
            // What this connection was told is replaced with the session.
            reading.questions.clear();
            reading.control = None;
            reading.ack = None;
            reading.returned = 0;
            reading.said = self.said;
            reading.warned = self.warnings.last().map_or(0, |(sequence, _)| *sequence);
        }
        let (history, tail) = match session::follow(&self.path, &cancel::CANCELLED) {
            Ok(read) => read,
            Err(error) if error.name() == "FileNotFound" => {
                // A session that has not begun has nothing to show yet.
                reading.tail = Some(session::Tail::new(&self.path, 0));
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        let log = tail.bytes();
        reading.cursor.log = log;
        reading.tail = Some(session::Tail::new(&self.path, log));
        self.seen = Some(self.seen.unwrap_or(0).max(log));
        self.skipped = history.skipped;
        let mut out = Vec::new();
        if reset {
            out.push(frame(None, &Event::Reset)?);
        }
        if self.skipped > 0 {
            out.push(frame(
                None,
                &Event::Note {
                    content: format!("{} earlier messages are not shown", self.skipped),
                },
            )?);
        }
        for record in history.tail {
            out.push(frame(None, &Event::Record(record))?);
        }
        Ok(out)
    }
}
fn events(serve: &Arc<Mutex<View>>, request: &http::Request, stream: &mut Stream) -> Result<()> {
    // A client that reconnects itself sends the id of the last event it
    // read; one that opens the stream afresh says where from, or nowhere.
    let mut reading = Reading::new(Cursor::parse(
        request
            .header("last-event-id")
            .or_else(|| request.query("from")),
    )?);
    let _pinned = Pinned::hold(serve);
    http::events(stream)?;
    // A stream waits on real time, not on the session's clock: nothing tells
    // it that a line was written.
    let polling = Clock::default();
    let mut idle = 0;
    while cancel::check(&cancel::CANCELLED).is_ok() {
        // A client that went away holds no connection and has seen nothing
        // of what comes next.
        if http::gone(stream) {
            break;
        }
        let frames = {
            let mut view = serve.lock().unwrap_or_else(|e| e.into_inner());
            view.connected()?;
            view.reading(&mut reading)?
        };
        if frames.is_empty() {
            // Nothing to say, and nothing said for a while: the client must
            // know lh is there.
            idle += 1;
            if idle >= STREAM_PING {
                idle = 0;
                stream.write_all(b": ping\n\n")?;
            }
            if polling.sleep(&cancel::CANCELLED, STREAM_WAIT).is_err() {
                break;
            }
            continue;
        }
        idle = 0;
        for frame in frames {
            stream.write_all(&frame)?;
        }
        // Written, so a client that reads its stream has read the log that
        // far, and the inputs it was sent are delivered; one that never
        // reads it has done neither.
        stream.flush()?;
        reading.written();
    }
    Ok(())
}
/// `GET /commands`: the `/` grammar, for the client's palette.
fn commands(stream: &mut Stream) -> Result<()> {
    let list: Vec<Value> = (command::entries())
        .map(|(name, usage, what)| json!({"name": name, "usage": usage, "what": what}))
        .collect();
    http::json(stream, 200, &list)
}
/// `GET /sessions`: the newest sessions, and which one this is.
fn sessions(serve: &Arc<Mutex<View>>, stream: &mut Stream) -> Result<()> {
    let mut serve = serve.lock().unwrap_or_else(|e| e.into_inner());
    serve.connected()?;
    serve.applied();
    let inventory = file::missing(session::inventory(&serve.sessions, SESSION_LIMIT))?;
    let current = serve.id();
    let mut list: Vec<Value> = match &inventory {
        Some(inventory) => (inventory.entries.iter())
            .filter(|entry| {
                web_id(&entry.id)
                    && entry
                        .settings
                        .as_ref()
                        .is_none_or(|settings| settings.profile == serve.cfg.name)
            })
            .map(|entry| {
                json!({
                    "id": entry.id,
                    "name": entry.settings.as_ref().and_then(|settings| settings.name.clone()),
                    "profile": entry.settings.as_ref().map(|settings| settings.profile.clone()),
                    "created_ms": entry.created_ms,
                    "current": entry.id == current,
                    "busy": session::busy(&entry.path),
                })
            })
            .collect(),
        None => Vec::new(),
    };
    if !list.iter().any(|entry| entry["id"] == current) {
        list.insert(
            0,
            json!({"id": current, "name": serve.name, "profile": serve.cfg.name,
            "current": true, "busy": serve.busy}),
        );
        list.truncate(SESSION_LIMIT);
    }
    http::json(
        stream,
        200,
        &json!({"current": current, "sessions": list, "name": serve.name,
            "incarnation": serve.client.as_ref().map(|client| &client.incarnation), "run": serve.run,
            "seen": serve.seen.unwrap_or(0)}),
    )
}
/// `POST /prompt`: a prompt, or a `/` command.
fn prompt(
    server: &Serve,
    serve: &Arc<Mutex<View>>,
    asked: Asked,
    parsed: Option<Command>,
    stream: &mut Stream,
) -> Result<()> {
    if let Some(command) = parsed
        .as_ref()
        .filter(|command| matches!(command.name, "new" | "session"))
    {
        let id = server.navigation(Command {
            name: command.name,
            arg: command.arg.clone(),
        })?;
        return http::json(
            stream,
            200,
            &json!({"ok": true, "reload": false, "navigate": page(&id)}),
        );
    }
    let mut serve = serve.lock().unwrap_or_else(|e| e.into_inner());
    // Help and a fresh name need no attachment. Commands with execution/log
    // preconditions must observe the authority even if this adapter was idle.
    if parsed.as_ref().is_some_and(|command| {
        !matches!(command.name, "help" | "q" | "profile")
            && (command.name != "name" || serve.path.exists() || serve.busy)
    }) {
        serve.connected()?;
    }
    serve.applied();
    let (reload, receipt) = match parsed {
        Some(command) if command.name == "rewind" => {
            serve.follow();
            let target = asked.target.as_ref().ok_or(Error::new("InvalidArgument"))?;
            serve.check_target(target)?;
            serve.idle()?;
            // A different browser may have advanced this adapter. Require
            // equality with the caller's observation, then retain rewind's
            // own writer/log checks rather than substituting that newer seen.
            if serve.seen != Some(target.seen) {
                return Err(Error::new("SessionChanged"));
            }
            (serve.command(command)?, None)
        }
        Some(command) if command.name == "compact" => {
            serve.idle()?;
            serve.start(
                Task::Compact(command.arg),
                asked.target.as_ref().ok_or(Error::new("InvalidArgument"))?,
            )?;
            (false, None)
        }
        Some(command) => (serve.command(command)?, None),
        None => (
            false,
            Some(serve.send(
                asked.text,
                asked.target.as_ref().ok_or(Error::new("InvalidArgument"))?,
            )?),
        ),
    };
    http::json(
        stream,
        200,
        &json!({"ok": true, "reload": reload, "receipt": receipt,
        "incarnation": serve.client.as_ref().map(|client| &client.incarnation), "run": serve.run,
            "seen": serve.seen.unwrap_or(0)}),
    )
}
/// `POST /answer`: the answer to a call that waits.
fn answer_request(serve: &Arc<Mutex<View>>, answer: Answer, stream: &mut Stream) -> Result<()> {
    let choice = match answer.choice {
        Choice::Allow => Approval::AllowOnce,
        Choice::Deny => Approval::Deny,
        Choice::Cancel => Approval::Cancelled,
    };
    let client = {
        let mut serve = serve.lock().unwrap_or_else(|e| e.into_inner());
        serve.connected()?;
        serve.applied();
        serve
            .client
            .as_ref()
            .filter(|client| client.incarnation == answer.incarnation)
            .filter(|_| serve.pending.contains_key(&(answer.id, answer.run)))
            .cloned()
    };
    let answered = match client {
        Some(client) => client.answer(answer.run, answer.id, choice)?,
        None => false,
    };
    http::json(stream, 200, &json!({"ok": answered}))
}
/// `POST /cancel`: stop only the observed incarnation and running turn.
fn cancel(serve: &Arc<Mutex<View>>, target: Target, stream: &mut Stream) -> Result<()> {
    let client = {
        let mut serve = serve.lock().unwrap_or_else(|e| e.into_inner());
        serve.connected()?;
        serve.applied();
        serve
            .client
            .as_ref()
            .filter(|client| client.incarnation == target.incarnation)
            .filter(|_| serve.run == Some(target.run))
            .cloned()
    };
    let running = match client {
        Some(client) => client.stop(target.run)?,
        None => false,
    };
    http::json(stream, 200, &json!({"ok": running}))
}
/// `GET /artifact/NAME`: what a call's output was saved as, in this session.
/// Only the names lh gives its own files are served, so no request can reach
/// another file.
fn artifact(serve: &Arc<Mutex<View>>, name: &str, stream: &mut Stream) -> Result<()> {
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
        cell::{Cell, RefCell},
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        sync::atomic::{AtomicBool, Ordering},
        thread,
        time::{Duration, Instant},
    };

    /// A server on a loopback port, and the flag that stops it.
    struct Server {
        port: u16,
        authorization: String,
        host: String,
        id: String,
        stop: Arc<AtomicBool>,
        dir: PathBuf,
        /// The clock the server and its turn share: a test moves it.
        clock: Clock,
        /// The offset the last event stream ended at: the next one resumes
        /// there, as the client does with the id of the last event it read.
        at: RefCell<String>,
        /// Observe idle detachment without pinning the cached adapter.
        view: std::sync::Weak<Mutex<View>>,
    }
    impl Server {
        /// One request: its status, and its body.
        fn request(&self, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
            let mut body = body.unwrap_or("").to_owned();
            let path = self.scoped(path);
            // Legacy happy-path helpers explicitly observe before submitting.
            // Race/validation tests use exchange/raw with a fixed payload.
            if method == "POST"
                && path.ends_with("/prompt")
                && let Ok(mut value) = serde_json::from_str::<Value>(&body)
                && value.get("target").is_none()
                && value
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| {
                        !text.starts_with('/')
                            || text
                                .strip_prefix('/')
                                .and_then(|line| command::parse(line).ok())
                                .is_some_and(|command| matches!(command.name, "compact" | "rewind"))
                    })
            {
                let observed = path.strip_suffix("prompt").unwrap().to_owned() + "sessions";
                let (status, state) = self.request("GET", &observed, None);
                assert_eq!(status, 200);
                value["target"] = json!({"incarnation": state["incarnation"], "run": state["run"], "seen": state["seen"]});
                body = value.to_string();
            }
            self.raw(&format!(
                "{method} {path} HTTP/1.1\r\nhost: {}\r\norigin: http://{}\r\n\
                 content-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                self.host,
                self.host,
                body.len()
            ))
        }
        fn scoped(&self, path: &str) -> String {
            if path == "/commands" || path.starts_with("/s/") {
                path.into()
            } else {
                format!("/s/{}{path}", self.id)
            }
        }
        /// A request as written: the client's content type is part of it.
        fn raw(&self, request: &str) -> (u16, Value) {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            stream.set_read_timeout(Some(HANG)).unwrap();
            let request = request.replacen(
                "\r\n",
                &format!("\r\nauthorization: {}\r\n", self.authorization),
                1,
            );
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
                "GET /s/{}/events?from={} HTTP/1.1\r\nhost: {}\r\n\r\n",
                self.id,
                self.at.borrow().as_str(),
                self.host
            );
            self.stream(&request, open, act, until)
        }
        /// The stream a client that reconnects opens: it names the id of the
        /// last event it read, not a query.
        fn resumed(
            &self,
            last: &str,
            act: impl FnMut(&[Value]),
            until: impl Fn(&[Value]) -> bool,
        ) -> Vec<Value> {
            let request = format!(
                "GET /s/{}/events HTTP/1.1\r\nhost: {}\r\nlast-event-id: {last}\r\n\r\n",
                self.id, self.host
            );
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
            let request = request.replacen(
                "\r\n",
                &format!("\r\nauthorization: {}\r\n", self.authorization),
                1,
            );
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
                    (None, Some(id)) => {
                        self.at.replace(id.to_owned());
                    }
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
        /// Control identity, observed before an action, never inside an
        /// endpoint as a fallback for omitted target fields.
        fn target(&self) -> Value {
            let (status, list) = self.request("GET", "/sessions", None);
            assert_eq!(status, 200);
            json!({"incarnation": list["incarnation"], "run": list["run"]})
        }
        fn other_view(&self) -> Client {
            let cfg = Config::load(&self.dir.join("config.json"), None).unwrap();
            Client::open(
                &cfg,
                &self.session(),
                &self.dir.join("sessions"),
                None,
                None,
                self.clock.clone(),
            )
            .unwrap()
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

            "environment": ["/bin/sh", "-c"],
            "endpoint": format!("{url}/model"),
            "model": model,
            "policy": policy,
        }));
        write(&dir.join("config.json"), config);
    }
    /// `dir/config.json` sending to `url`, and a server over `dir`.
    fn start(dir: &Path, url: &str, policy: Value) -> Server {
        remade(dir, url, policy.clone(), "fixture");
        let path = dir.join("config.json");
        let cfg = Config::load(&path, None).unwrap();
        let sessions = dir.join("sessions");
        let clock = Clock::test(None);
        let serve = Serve::new(cfg, &path, &sessions, None, None, clock.clone()).unwrap();
        let id = serve.initial.clone();
        let view = Arc::downgrade(&serve.view(&id).unwrap());
        let local = Local::bind(dir, "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = local.bound.ipv4.local_addr().unwrap().port();
        let authorization = local.capability.header();
        let host = local.host.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        thread::spawn(move || serve.listen(local, &flag).unwrap());
        Server {
            port,
            authorization,
            host,
            id,
            stop,
            dir: dir.to_owned(),
            clock,
            at: RefCell::new("0".into()),
            view,
        }
    }
    fn server(dir: &Path, url: &str, policy: Value) -> Server {
        start(dir, url, policy)
    }

    fn answer_body(event: &Value, choice: &str) -> String {
        json!({"incarnation": event["incarnation"], "run": event["run"], "id": event["id"], "choice": choice}).to_string()
    }

    fn entry(dir: &Path, url: &str) -> Serve {
        remade(dir, url, json!({}), "fixture");
        let path = dir.join("config.json");
        Serve::new(
            Config::load(&path, None).unwrap(),
            &path,
            &dir.join("sessions"),
            None,
            None,
            Clock::test(None),
        )
        .unwrap()
    }
    fn exchange(
        server: &Serve,
        access: &Access,
        method: &str,
        path: &str,
        payload: Option<Value>,
    ) -> (u16, Value, String) {
        let host = access.host();
        let mut headers = vec![
            ("host".into(), host.into()),
            ("content-type".into(), "application/json".into()),
        ];
        match access {
            Access::Proxy { origin, .. } => headers.push(("origin".into(), origin.clone())),
            Access::Local { capability, host } => {
                headers.push(("authorization".into(), capability.header()));
                headers.push(("origin".into(), format!("http://{host}")));
            }
        }
        let request = http::Request {
            method: method.into(),
            target: path.into(),
            headers,
            body: payload
                .map(|value| value.to_string().into_bytes())
                .unwrap_or_default(),
        };
        let (status, bytes, head) = exchange_request(server, access, request);
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            head,
        )
    }
    fn exchange_request(
        server: &Serve,
        access: &Access,
        request: http::Request,
    ) -> (u16, Vec<u8>, String) {
        use std::os::unix::net::UnixStream;
        let (mut client, stream) = UnixStream::pair().unwrap();
        let mut text = Vec::new();
        thread::scope(|scope| {
            let worker =
                scope.spawn(move || route(server, access, request, Stream::Unix(stream)).unwrap());
            client.read_to_end(&mut text).unwrap();
            worker.join().unwrap();
        });
        let end = text
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let head = String::from_utf8(text[..end].to_vec()).unwrap();
        (
            head.split_whitespace().nth(1).unwrap().parse().unwrap(),
            text[end + 4..].to_vec(),
            head,
        )
    }
    fn observed(view: &mut View) -> Observed {
        view.connected().unwrap();
        view.applied();
        Observed {
            incarnation: view.client.as_ref().unwrap().incarnation.clone(),
            run: view.run,
            seen: view.seen.unwrap_or(0),
        }
    }
    fn start_view(view: &mut View, task: Task) {
        let target = observed(view);
        view.start(task, &target).unwrap();
    }
    fn wait_question(view: &SharedView) -> Value {
        let deadline = Instant::now() + HANG;
        loop {
            let mut view = view.lock().unwrap();
            view.applied();
            if let Some(question) = view.pending.values().next() {
                return json!({"incarnation": view.client.as_ref().unwrap().incarnation,
                    "run": question.run, "id": question.id});
            }
            assert!(Instant::now() < deadline, "no shared approval");
            drop(view);
            thread::yield_now();
        }
    }

    fn wait_idle(view: &SharedView) {
        let deadline = Instant::now() + HANG;
        loop {
            let mut state = view.lock().unwrap();
            state.applied();
            if !state.busy {
                break;
            }
            assert!(Instant::now() < deadline, "browser work did not finish");
            drop(state);
            thread::yield_now();
        }
    }
    fn wait_finished(client: &Client, run: u64) -> crate::runtime::Finished {
        let deadline = Instant::now() + HANG;
        loop {
            if let Some(done) = client
                .poll()
                .unwrap()
                .finished
                .into_iter()
                .find(|done| done.run == run)
            {
                return done;
            }
            assert!(Instant::now() < deadline, "run {run} did not finish");
            thread::yield_now();
        }
    }
    fn wait_recovery(view: &SharedView) {
        let deadline = Instant::now() + HANG;
        loop {
            let mut state = view.lock().unwrap();
            state.applied();
            if !state.returned.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "browser did not recover orphaned input"
            );
            drop(state);
            thread::yield_now();
        }
    }
    fn wait_returned(client: &Client) -> Returned {
        let deadline = Instant::now() + HANG;
        loop {
            let mut returned = client.poll().unwrap().returned;
            if !returned.is_empty() {
                assert_eq!(returned.len(), 1);
                return returned.remove(0);
            }
            assert!(
                Instant::now() < deadline,
                "detached input was not re-orphaned"
            );
            thread::yield_now();
        }
    }
    /// The frames one browser connection reads, decoded.
    fn read(state: &mut View, reading: &mut Reading) -> Vec<Value> {
        state
            .reading(reading)
            .unwrap()
            .iter()
            .map(|frame| {
                let frame = std::str::from_utf8(frame).unwrap();
                serde_json::from_str(
                    frame
                        .lines()
                        .find_map(|line| line.strip_prefix("data: "))
                        .expect("every frame carries its event"),
                )
                .unwrap()
            })
            .collect()
    }
    /// A connection that has read nothing yet.
    fn fresh() -> Reading {
        Reading::new(Cursor::default())
    }
    /// A browser that holds the view open: it is a live recipient, and the
    /// listener does not detach it.
    fn watch(view: &SharedView) -> Pinned {
        Pinned::hold(view)
    }
    /// The settings two views of one session record are taken from the log.
    fn current(state: &mut View) -> Vec<Value> {
        state.connected().unwrap();
        catch_up(state)
    }
    /// Everything a browser that just opened the stream reads, writing each
    /// batch as a real one does.
    fn catch_up(state: &mut View) -> Vec<Value> {
        let mut reading = fresh();
        let mut out = Vec::new();
        loop {
            let batch = read(state, &mut reading);
            if batch.is_empty() {
                return out;
            }
            out.extend(batch);
            reading.written();
        }
    }
    /// An origin loses an input to the strict log guard, then detaches.
    /// The passive browser stays attached but has no receiving SSE stream.
    fn orphan_input(view: &SharedView, text: &str) -> Client {
        let mut state = view.lock().unwrap();
        let (mut log, _) = session::Session::open(&state.path).unwrap();
        log.start(
            session::Header {
                environment: state.cfg.profile.environment.clone(),
                created_ms: 0,
            },
            turn::frame(&state.cfg, &[]),
        )
        .unwrap();
        log.append(Record::Settings(state.settings())).unwrap();
        drop(log);
        state.connected().unwrap();
        let origin = Client::open(
            &state.cfg,
            &state.path,
            &state.sessions,
            Some(0),
            None,
            state.clock.clone(),
        )
        .unwrap();
        let receipt = origin
            .submit_target(text, Some(0), &origin.incarnation, None)
            .unwrap();
        drop(state);
        let finished = wait_finished(&origin, receipt.run);
        assert_eq!(finished.error.as_deref(), Some("SessionChanged"));
        assert!(!finished.recorded);
        // Keep an independent view alive across cache eviction, without
        // claiming the origin's input before its detach.
        let state = view.lock().unwrap();
        let observer = Client::open(
            &state.cfg,
            &state.path,
            &state.sessions,
            None,
            None,
            state.clock.clone(),
        )
        .unwrap();
        drop(state);
        drop(origin);
        observer
    }

    fn local_request(method: &str, target: &str, authorization: Vec<String>) -> http::Request {
        let mut headers = vec![
            ("host".into(), "lh-fixture.localhost:8790".into()),
            ("origin".into(), "http://lh-fixture.localhost:8790".into()),
            ("content-type".into(), "application/json".into()),
        ];
        headers.extend(
            authorization
                .into_iter()
                .map(|value| ("authorization".into(), value)),
        );
        http::Request {
            method: method.into(),
            target: target.into(),
            headers,
            body: b"not json".to_vec(),
        }
    }

    #[test]
    fn all_nonstatic_routes_require_this_start_capability_before_lookup_or_effects() {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        let access = Access::local();
        let Access::Local { capability, .. } = &access else {
            unreachable!()
        };
        let other = local::Capability::new().unwrap();
        let used = server.views.lock().unwrap().used;
        for (method, path) in [
            ("GET", "/commands".to_owned()),
            ("GET", format!("/s/{}/sessions", server.initial)),
            ("GET", format!("/s/{}/events", server.initial)),
            ("GET", format!("/s/{}/artifact/tool-1.bin", server.initial)),
            ("POST", format!("/s/{}/prompt", server.initial)),
            ("POST", format!("/s/{}/answer", server.initial)),
            ("POST", format!("/s/{}/cancel", server.initial)),
            ("GET", "/s/nonexistent/sessions".to_owned()),
            ("POST", "/s/nonexistent/prompt".to_owned()),
            ("GET", "/future-route".to_owned()),
            ("POST", "/".to_owned()),
            ("POST", format!("/s/{}/", server.initial)),
        ] {
            for (headers, query) in [
                (vec![], false),
                (vec!["Bearer wrong".into()], false),
                (vec![other.header()], false),
                (vec![capability.header(), capability.header()], false),
                (vec![capability.header(), "Bearer wrong".into()], false),
                (vec![], true),
            ] {
                let target = if query {
                    format!(
                        "{path}?cap={}",
                        capability.header().strip_prefix("Bearer ").unwrap()
                    )
                } else {
                    path.clone()
                };
                let request = local_request(method, &target, headers);
                assert_eq!(
                    authorize(&access, &request).unwrap_err().name(),
                    "Unauthorized"
                );
                let (status, body, _) = exchange_request(&server, &access, request);
                assert_eq!(status, 401, "{method} {path}");
                assert_eq!(body, br#"{"error":"Unauthorized"}"#);
                let views = server.views.lock().unwrap();
                assert_eq!(views.used, used);
                assert_eq!(views.entries.len(), 1);
                assert!(
                    views
                        .entries
                        .values()
                        .all(|(view, _)| view.lock().unwrap().client.is_none())
                );
                assert!(!crate::runtime::socket_path(tmp.path()).unwrap().exists());
                assert_eq!(
                    std::fs::read_dir(tmp.path().join("sessions"))
                        .unwrap()
                        .count(),
                    0
                );
            }
        }
        assert_eq!(exchange(&server, &access, "GET", "/commands", None).0, 200);
    }

    #[test]
    fn public_shells_are_identical_for_real_and_invented_ids_without_cache_admission() {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        for access in [
            Access::local(),
            Access::proxy("https://phone.example").unwrap(),
        ] {
            let used = server.views.lock().unwrap().used;
            let mut bodies = Vec::new();
            for path in [
                page(&server.initial),
                "/s/nonexistent/".into(),
                "/s/parent/child/".into(),
            ] {
                let mut request = local_request("GET", &path, vec![]);
                if let Access::Proxy { host, origin } = &access {
                    request.headers[0].1 = host.clone();
                    request.headers[1].1 = origin.clone();
                }
                let (status, body, head) = exchange_request(&server, &access, request);
                assert_eq!(status, 200);
                assert!(head.contains("cache-control: no-store"));
                assert!(head.contains("referrer-policy: no-referrer"));
                assert!(head.contains("script-src 'sha256-"));
                assert!(head.contains("frame-ancestors 'none'"));
                assert!(head.contains("worker-src 'none'"));
                assert!(head.contains("x-content-type-options: nosniff"));
                bodies.push(body);
            }
            assert!(bodies.windows(2).all(|pair| pair[0] == pair[1]));
            assert_eq!(server.views.lock().unwrap().used, used);
            if matches!(access, Access::Local { .. }) {
                let (_, root, _) =
                    exchange_request(&server, &access, local_request("GET", "/", vec![]));
                assert_eq!(root, bodies[0]);
            } else {
                let (status, _, head) = exchange(&server, &access, "GET", "/", None);
                assert_eq!(status, 303);
                assert!(head.contains(&format!("location: /s/{}/", server.initial)));
            }
        }
        assert!(
            server
                .views
                .lock()
                .unwrap()
                .entries
                .values()
                .all(|(view, _)| view.lock().unwrap().client.is_none())
        );
        assert!(!crate::runtime::socket_path(tmp.path()).unwrap().exists());
    }

    #[test]
    fn prepared_local_endpoint_uses_actual_port_and_cleans_up_when_not_run() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempdir();
        let endpoint = Local::bind(tmp.path(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = endpoint.bound.ipv4.local_addr().unwrap();
        assert_ne!(address.port(), 0);
        let path = endpoint.link.path();
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
        let html = std::fs::read_to_string(&path).unwrap();
        assert!(html.contains(&format!("http://{}/#cap=", endpoint.host)));
        let secret = endpoint.capability.header();
        let secret = secret.strip_prefix("Bearer ").unwrap();
        assert!(!path.to_string_lossy().contains(secret));
        let mut stderr = Vec::new();
        endpoint.announce(&mut stderr).unwrap();
        let stderr = String::from_utf8(stderr).unwrap();
        assert_eq!(stderr, format!("lh: {}\n", path.display()));
        assert!(!stderr.contains(secret));
        assert!(!stderr.contains("http://"));
        drop(endpoint);
        assert!(!path.exists());
        let _released = TcpListener::bind(address).unwrap();
    }

    #[test]
    fn ipv6_port_squat_refuses_before_creating_the_private_state_root() {
        let tmp = tempdir();
        let squatter = match TcpListener::bind(("::1", 0)) {
            Ok(listener) => listener,
            Err(error) if error.raw_os_error() == Some(libc::EADDRNOTAVAIL) => {
                eprintln!("IPv6 port-squat regression unavailable: loopback EADDRNOTAVAIL");
                return;
            }
            Err(error) => panic!("IPv6 port-squat setup: {error}"),
        };
        let port = squatter.local_addr().unwrap().port();
        let state = tmp.path().join("not-created");
        assert!(Local::bind(&state, ([127, 0, 0, 1], port).into()).is_err());
        assert!(
            !state.exists(),
            "no private file or root before both binds succeed"
        );
        let _released = TcpListener::bind(("127.0.0.1", port)).unwrap();
    }

    #[test]
    fn restart_rotates_origin_and_all_routes_reject_old_or_alias_authorities() {
        let tmp = tempdir();
        let previous = Local::bind(tmp.path(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = previous.bound.ipv4.local_addr().unwrap().port();
        let old_host = previous.host.clone();
        let old_key = previous.capability.header();
        drop(previous);
        let current = Local::bind(tmp.path(), ([127, 0, 0, 1], port).into()).unwrap();
        assert_ne!(current.host, old_host);
        assert!(!current.capability.accepts(Some(&old_key)));
        let name = current
            .host
            .strip_prefix("lh-")
            .unwrap()
            .split_once(".localhost:")
            .unwrap()
            .0;
        assert_eq!(name.len(), 40);
        assert!(
            name.bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        let access = Access::Local {
            capability: current.capability.clone(),
            host: current.host.clone(),
        };
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        let used = server.views.lock().unwrap().used;
        for (method, path) in [
            ("GET", "/".into()),
            ("GET", page(&server.initial)),
            ("GET", "/commands".into()),
            ("GET", format!("/s/{}/sessions", server.initial)),
            ("GET", format!("/s/{}/events", server.initial)),
            ("GET", format!("/s/{}/artifact/tool-0.bin", server.initial)),
            ("POST", format!("/s/{}/prompt", server.initial)),
            ("POST", format!("/s/{}/answer", server.initial)),
            ("POST", format!("/s/{}/cancel", server.initial)),
        ] {
            for host in [
                old_host.clone(),
                format!("127.0.0.1:{port}"),
                format!("localhost:{port}"),
                format!("[::1]:{port}"),
                format!("lh-other.localhost:{port}"),
                current.host.rsplit_once(':').unwrap().0.into(),
            ] {
                let mut request = local_request(method, &path, vec![current.capability.header()]);
                request.headers[0].1 = host;
                request.headers[1].1 = format!("http://{}", current.host);
                let (status, body, _) = exchange_request(&server, &access, request);
                assert_eq!(status, 403);
                assert_eq!(body, br#"{"error":"InvalidHost"}"#);
            }
            let mut request = local_request(method, &path, vec![current.capability.header()]);
            request.headers[0].1 = current.host.clone();
            request.headers[1].1 = format!("http://{old_host}");
            assert_eq!(exchange_request(&server, &access, request).0, 403);
        }
        assert_eq!(server.views.lock().unwrap().used, used);
        assert!(!crate::runtime::socket_path(tmp.path()).unwrap().exists());
    }

    #[test]
    fn navigation_is_page_local_and_fresh_ids_are_reserved_without_runtime_attachments() {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        let first = server.initial.clone();
        let first_view = server.view(&first).unwrap();
        let (status, answer, _) = exchange(
            &server,
            &Access::local(),
            "POST",
            &format!("/s/{first}/prompt"),
            Some(json!({"text": "/new second"})),
        );
        assert_eq!(status, 200);
        let destination = answer["navigate"].as_str().unwrap();
        let (second, action) = selected(destination).unwrap();
        assert_eq!(action, "");
        assert_ne!(first, second);
        assert_eq!(first_view.lock().unwrap().id(), first);
        let second_view = server.view(second).unwrap();
        assert_eq!(second_view.lock().unwrap().name.as_deref(), Some("second"));
        assert!(first_view.lock().unwrap().client.is_none());
        assert!(second_view.lock().unwrap().client.is_none());
        assert!(!crate::runtime::socket_path(tmp.path()).unwrap().exists());
        assert_eq!(
            std::fs::read_dir(tmp.path().join("sessions"))
                .unwrap()
                .count(),
            0
        );
        let (_, back, _) = exchange(
            &server,
            &Access::local(),
            "POST",
            &format!("/s/{second}/prompt"),
            Some(json!({"text": format!("/session {first}")})),
        );
        assert_eq!(back["navigate"], page(&first));
        assert_eq!(second_view.lock().unwrap().id(), second);
        let (status, body, _) = exchange(&server, &Access::local(), "GET", "/", None);
        assert_eq!(status, 200);
        assert_eq!(body["navigate"], page(&first));
        assert_eq!(
            exchange(&server, &Access::local(), "GET", "/sessions", None).0,
            404
        );
    }

    #[test]
    fn cache_bounds_reservations_and_returns_503_when_every_view_is_pinned() {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        let mut pinned = vec![server.view(&server.initial).unwrap()];
        for _ in 1..VIEW_LIMIT {
            let id = server.reserve(None).unwrap();
            pinned.push(server.view(&id).unwrap());
        }
        assert_eq!(server.views.lock().unwrap().entries.len(), VIEW_LIMIT);
        let (status, body, _) = exchange(
            &server,
            &Access::local(),
            "POST",
            &format!("/s/{}/prompt", server.initial),
            Some(json!({"text": "/new refused"})),
        );
        assert_eq!(status, 503);
        assert_eq!(body["error"], "ViewLimit");
        pinned.pop();
        for _ in 0..VIEW_LIMIT * 2 {
            server.reserve(None).unwrap();
        }
        assert_eq!(server.views.lock().unwrap().entries.len(), VIEW_LIMIT);
        assert_eq!(
            std::fs::read_dir(tmp.path().join("sessions"))
                .unwrap()
                .count(),
            0
        );
        assert!(!crate::runtime::socket_path(tmp.path()).unwrap().exists());
    }

    #[test]
    fn session_locks_are_independent_and_arbitrary_urls_cannot_create_sessions() {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        let first = server.view(&server.initial).unwrap();
        let second = server.reserve(None).unwrap();
        let _held = first.lock().unwrap();
        assert!(server.views.try_lock().is_ok());
        assert_eq!(
            exchange(
                &server,
                &Access::local(),
                "POST",
                &format!("/s/{second}/prompt"),
                Some(json!({"text": "/help"}))
            )
            .0,
            200
        );
        assert_eq!(
            exchange(&server, &Access::local(), "GET", "/s/unreserved/", None).0,
            200
        );
        for path in [
            "/s/../",
            "/s/%2e%2e/",
            "/s/one//two/",
            "/s/.hidden/",
            "/s/name%2fchild/events",
        ] {
            assert_eq!(
                exchange(&server, &Access::local(), "GET", path, None).0,
                400,
                "{path}"
            );
        }
        assert!(!tmp.path().join("sessions/unreserved").exists());
        assert_eq!(
            selected("/s/parent/child/events").unwrap(),
            ("parent/child", "events")
        );
        assert_eq!(
            selected("/s/parent/artifact/events").unwrap(),
            ("parent/artifact", "events")
        );
        assert_eq!(
            selected("/s/parent/child/artifact/tool-0.bin").unwrap(),
            ("parent/child", "artifact/tool-0.bin")
        );
    }

    #[test]
    fn evicting_an_adapter_preserves_work_and_reopening_rereads_the_session() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "pending", "touch never")])))),
            response(&chat(None)),
        ]);
        let server = entry(tmp.path(), &peer.url);
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        start_view(
            &mut view.lock().unwrap(),
            Task::Prompt("survive eviction".into()),
        );
        let question = wait_question(&view);
        let path = view.lock().unwrap().path.clone();
        drop(view);
        for _ in 0..VIEW_LIMIT {
            server.reserve(None).unwrap();
        }
        assert!(!server.views.lock().unwrap().entries.contains_key(&id));
        assert!(session::busy(&path), "eviction cancelled accepted work");
        let reopened = server.view(&id).unwrap();
        {
            let mut view = reopened.lock().unwrap();
            view.connected().unwrap();
            view.applied();
            assert_eq!(view.pending.len(), 1);
            let events = catch_up(&mut view);
            assert_eq!(asked(&events), ["survive eviction"]);
            assert!(
                events.iter().any(|event| event["type"] == "approval"),
                "a view that joined late is not told what waits: {events:?}"
            );
        }
        assert_eq!(
            exchange(
                &server,
                &Access::local(),
                "POST",
                &format!("/s/{id}/answer"),
                Some(serde_json::from_str(&answer_body(&question, "deny")).unwrap())
            )
            .1["ok"],
            true
        );
        let deadline = Instant::now() + HANG;
        loop {
            let mut view = reopened.lock().unwrap();
            view.applied();
            if !view.busy {
                break;
            }
            assert!(Instant::now() < deadline);
            drop(view);
            thread::yield_now();
        }
        assert!(!tmp.path().join("never").exists());
        assert_eq!(
            records(&path.join("conversation.jsonl")).last().unwrap()["outcome"],
            "completed"
        );
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn cross_session_answer_and_cancel_targets_are_never_retargeted() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "first", "touch never-first")])))),
            response(&chat(Some(json!([call(
                0,
                "second",
                "touch never-second"
            )])))),
        ]);
        let server = entry(tmp.path(), &peer.url);
        let first = server.view(&server.initial).unwrap();
        start_view(&mut first.lock().unwrap(), Task::Prompt("first".into()));
        let target = wait_question(&first);
        let second_id = server.reserve(None).unwrap();
        let second = server.view(&second_id).unwrap();
        start_view(&mut second.lock().unwrap(), Task::Prompt("second".into()));
        let second_target = wait_question(&second);
        assert_ne!(target["run"], second_target["run"]);
        let answer = serde_json::from_str(&answer_body(&target, "allow")).unwrap();
        assert_eq!(
            exchange(
                &server,
                &Access::local(),
                "POST",
                &format!("/s/{second_id}/answer"),
                Some(answer)
            )
            .1["ok"],
            false
        );
        let cancel = json!({"incarnation": target["incarnation"], "run": target["run"]});
        assert_eq!(
            exchange(
                &server,
                &Access::local(),
                "POST",
                &format!("/s/{second_id}/cancel"),
                Some(cancel)
            )
            .1["ok"],
            false
        );
        assert_eq!(second.lock().unwrap().run, second_target["run"].as_u64());
        for (id, target) in [(&server.initial, target), (&second_id, second_target)] {
            let target = json!({"incarnation": target["incarnation"], "run": target["run"]});
            assert_eq!(
                exchange(
                    &server,
                    &Access::local(),
                    "POST",
                    &format!("/s/{id}/cancel"),
                    Some(target)
                )
                .1["ok"],
                true
            );
        }
        let deadline = Instant::now() + HANG;
        for view in [&first, &second] {
            loop {
                let mut state = view.lock().unwrap();
                state.applied();
                if !state.busy {
                    break;
                }
                assert!(Instant::now() < deadline);
                drop(state);
                thread::yield_now();
            }
        }
        assert!(!tmp.path().join("never-first").exists());
        assert!(!tmp.path().join("never-second").exists());
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn a_delayed_browser_prompt_cannot_join_a_successor_run() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "first", "touch never-first")])))),
            response(&chat(Some(json!([call(
                0,
                "second",
                "touch never-second"
            )])))),
        ]);
        let server = entry(tmp.path(), &peer.url);
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        start_view(&mut view.lock().unwrap(), Task::Prompt("first".into()));
        let first = wait_question(&view);
        let stale = json!({"incarnation": first["incarnation"], "run": first["run"]});
        assert_eq!(
            exchange(
                &server,
                &Access::local(),
                "POST",
                &format!("/s/{id}/cancel"),
                Some(stale.clone())
            )
            .1["ok"],
            true
        );
        let deadline = Instant::now() + HANG;
        loop {
            let mut state = view.lock().unwrap();
            state.applied();
            if !state.busy {
                break;
            }
            assert!(Instant::now() < deadline);
            drop(state);
            thread::yield_now();
        }
        let terminal = {
            let state = view.lock().unwrap();
            Client::open(
                &state.cfg,
                &state.path,
                &state.sessions,
                None,
                None,
                state.clock.clone(),
            )
            .unwrap()
        };
        let second = terminal
            .start(Task::Prompt("successor".into()), None)
            .unwrap();
        let question = wait_question(&view);
        assert_ne!(second.run, first["run"].as_u64().unwrap());
        assert_eq!(question["run"], second.run);
        let (status, failure, _) = exchange(
            &server,
            &Access::local(),
            "POST",
            &format!("/s/{id}/prompt"),
            Some(json!({"text": "late browser input", "target": {
                "incarnation": stale["incarnation"], "run": stale["run"], "seen": 0,
            }})),
        );
        assert_eq!(status, 409);
        assert_eq!(failure["error"], "RuntimeChanged");
        let update = terminal.poll().unwrap();
        assert_eq!(update.busy, Some(second.run));
        assert_eq!(update.questions.len(), 1);
        assert!(terminal.stop(second.run).unwrap());
        loop {
            if terminal.poll().unwrap().busy.is_none() {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let state = view.lock().unwrap();
        assert!(
            !records(&state.path.join("conversation.jsonl"))
                .iter()
                .any(|record| record["message"]["content"] == "late browser input")
        );
        assert!(!tmp.path().join("never-first").exists());
        assert!(!tmp.path().join("never-second").exists());
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn an_observed_idle_prompt_cannot_join_work_started_by_another_view() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(Some(json!([call(
            0,
            "busy",
            "touch never"
        )]))))]);
        let server = entry(tmp.path(), &peer.url);
        let id = server.initial.clone();
        let (_, idle, _) = exchange(
            &server,
            &Access::local(),
            "GET",
            &format!("/s/{id}/sessions"),
            None,
        );
        assert!(idle["incarnation"].is_string());
        assert!(idle["run"].is_null());
        let view = server.view(&id).unwrap();
        let terminal = {
            let state = view.lock().unwrap();
            Client::open(
                &state.cfg,
                &state.path,
                &state.sessions,
                None,
                None,
                state.clock.clone(),
            )
            .unwrap()
        };
        let active = terminal
            .start(Task::Prompt("someone else's work".into()), Some(0))
            .unwrap();
        wait_question(&view);
        for (incarnation, error) in [
            (idle["incarnation"].clone(), "RuntimeChanged"),
            (json!("previous-runtime"), "RuntimeIncarnation"),
        ] {
            let (status, failure, _) = exchange(
                &server,
                &Access::local(),
                "POST",
                &format!("/s/{id}/prompt"),
                Some(
                    json!({"text": "observed idle", "target": {"incarnation": incarnation, "run": null, "seen": idle["seen"]}}),
                ),
            );
            assert_eq!(status, 409);
            assert_eq!(failure["error"], error);
        }
        assert_eq!(exchange(&server, &Access::local(), "POST", &format!("/s/{id}/prompt"),
            Some(json!({"text": "/compact", "target": {"incarnation": idle["incarnation"], "run": null, "seen": idle["seen"]}}))).0, 409);
        assert_eq!(terminal.poll().unwrap().busy, Some(active.run));
        assert!(terminal.stop(active.run).unwrap());
        let deadline = Instant::now() + HANG;
        loop {
            if terminal.poll().unwrap().busy.is_none() {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let state = view.lock().unwrap();
        assert!(
            !records(&state.path.join("conversation.jsonl"))
                .iter()
                .any(|record| record["message"]["content"] == "observed idle")
        );
        assert!(!tmp.path().join("never").exists());
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn a_delayed_idle_target_cannot_answer_later_idle_history_even_after_adapter_delivery() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let server = entry(tmp.path(), &peer.url);
        let id = server.initial.clone();
        let (_, idle, _) = exchange(
            &server,
            &Access::local(),
            "GET",
            &format!("/s/{id}/sessions"),
            None,
        );
        assert!(idle["run"].is_null());
        assert_eq!(idle["seen"], 0);
        let stale = json!({"incarnation": idle["incarnation"], "run": null, "seen": idle["seen"]});
        let view = server.view(&id).unwrap();
        let terminal = {
            let state = view.lock().unwrap();
            Client::open(
                &state.cfg,
                &state.path,
                &state.sessions,
                None,
                None,
                state.clock.clone(),
            )
            .unwrap()
        };
        let other = terminal
            .start(Task::Prompt("another view's complete turn".into()), Some(0))
            .unwrap();
        assert_eq!(
            wait_finished(&terminal, other.run).outcome,
            Some(session::Outcome::Completed)
        );
        wait_idle(&view);
        for edited in [false, true] {
            let path = view.lock().unwrap().path.clone();
            if edited {
                let (history, _) = session::follow(&path, &cancel::CANCELLED).unwrap();
                session::edit(
                    &path,
                    &history.messages,
                    vec![session::Entry::Keep(0)],
                    &cancel::CANCELLED,
                )
                .unwrap();
                view.lock().unwrap().follow();
            }
            // Another browser can advance this shared adapter. A delayed
            // request must still carry its own older, explicitly idle cutoff.
            {
                let mut state = view.lock().unwrap();
                let _ = current(&mut state);
                state.applied();
                assert!(state.seen.unwrap() > idle["seen"].as_u64().unwrap());
            }
            let (_, current, _) = exchange(
                &server,
                &Access::local(),
                "GET",
                &format!("/s/{id}/sessions"),
                None,
            );
            assert_eq!(current["incarnation"], idle["incarnation"]);
            assert!(current["run"].is_null());
            assert!(current["seen"].as_u64().unwrap() > 0);
            let before = std::fs::read(path.join("conversation.jsonl")).unwrap();
            for text in [
                "delayed browser inference",
                "/compact retain decisions",
                "/rewind",
            ] {
                let (status, accepted, _) = exchange(
                    &server,
                    &Access::local(),
                    "POST",
                    &format!("/s/{id}/prompt"),
                    Some(json!({"text": text, "target": stale.clone()})),
                );
                if text == "/rewind" {
                    assert_eq!(status, 409, "{accepted}");
                    assert_eq!(accepted["error"], "SessionChanged");
                } else {
                    assert_eq!(status, 200, "{accepted}");
                    let run = accepted["run"].as_u64().unwrap();
                    assert_ne!(run, other.run);
                    let finished = wait_finished(&terminal, run);
                    assert_eq!(finished.error.as_deref(), Some("SessionChanged"));
                    assert!(!finished.recorded);
                    wait_idle(&view);
                }
                assert_eq!(
                    std::fs::read(path.join("conversation.jsonl")).unwrap(),
                    before,
                    "stale {text:?} changed idle history (rewound={edited})"
                );
            }
        }
        assert_eq!(
            peer.finish().len(),
            1,
            "stale work must never reach inference"
        );
    }

    #[test]
    fn zero_subscriber_polling_never_claims_or_acknowledges_orphaned_input() {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        let view = server.view(&server.initial).unwrap();
        let text = "not sent\nkeep every line";
        let observer = orphan_input(&view, text);
        for _ in 0..3 {
            view.lock().unwrap().applied();
        }
        // No browser reads this view, so it claims nothing and acknowledged
        // nothing: the text is still recoverable by another view, whole.
        assert!(view.lock().unwrap().returned.is_empty());
        assert_eq!(wait_returned(&observer).text, text);
    }

    #[test]
    fn cache_eviction_without_sse_delivery_reorphans_the_complete_returned_input() {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        let text = "returned first line\nreturned second line";
        let observer = orphan_input(&view, text);
        let watching = watch(&view);
        wait_recovery(&view);
        assert_eq!(
            view.lock().unwrap().returned.values().next().unwrap().text,
            text
        );
        drop(watching);
        drop(view);
        for _ in 0..VIEW_LIMIT {
            server.reserve(None).unwrap();
        }
        assert!(!server.views.lock().unwrap().entries.contains_key(&id));
        assert_eq!(wait_returned(&observer).text, text);
    }

    #[test]
    fn only_a_written_frame_acknowledges_a_returned_input() {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        let view = server.view(&server.initial).unwrap();
        let text = "all returned text\nincluding the next line";
        let observer = orphan_input(&view, text);
        let watching = watch(&view);
        wait_recovery(&view);
        let mut state = view.lock().unwrap();
        let mut reading = fresh();
        let mut events = Vec::new();
        loop {
            let batch = read(&mut state, &mut reading);
            if batch.is_empty() {
                break;
            }
            events.extend(batch);
        }
        assert_eq!(
            events
                .iter()
                .find(|event| event["type"] == "returned")
                .unwrap()["text"],
            text
        );
        // Built is not written, and neither one acknowledges. The adapter
        // still owns the recovery until a client actually took it.
        assert_eq!(state.returned.len(), 1);
        assert!(
            observer.poll().unwrap().returned.is_empty(),
            "the adapter still owns recovery"
        );
        reading.written();
        let _ = read(&mut state, &mut reading);
        assert!(state.returned.is_empty());
        drop(state);
        drop(watching);
        view.lock().unwrap().detach();
        assert!(
            observer.poll().unwrap().returned.is_empty(),
            "successful delivery was explicitly ACKed"
        );
    }

    #[test]
    fn execution_requires_an_explicit_valid_observation_before_cache_or_runtime_work() {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        let id = server.initial.clone();
        for payload in [
            json!({"text": "missing"}),
            json!({"text": "missing", "target": null}),
            json!({"text": "missing", "target": {}}),
            json!({"text": "missing run", "target": {"incarnation": "runtime", "seen": 0}}),
            json!({"text": "missing incarnation", "target": {"run": null, "seen": 0}}),
            json!({"text": "missing seen", "target": {"incarnation": "runtime", "run": null}}),
            json!({"text": "invalid", "target": {"incarnation": "", "run": null, "seen": 0}}),
            json!({"text": "invalid", "target": {"incarnation": "runtime", "run": 0, "seen": 0}}),
            json!({"text": "invalid", "target": {"incarnation": "runtime", "run": -1, "seen": 0}}),
            json!({"text": "invalid", "target": {"incarnation": "runtime", "run": "null", "seen": 0}}),
            json!({"text": "invalid", "target": {"incarnation": "runtime", "run": null, "seen": null}}),
            json!({"text": "invalid", "target": {"incarnation": "runtime", "run": null, "seen": -1}}),
            json!({"text": "invalid", "target": {"incarnation": "runtime", "run": null, "seen": "0"}}),
            json!({"text": "invalid", "target": {"incarnation": "runtime", "run": null, "seen": 0, "extra": 1}}),
            json!({"text": "/compact"}),
            json!({"text": "/compact", "target": {"incarnation": "runtime", "run": null}}),
            json!({"text": "/rewind"}),
            json!({"text": "/rewind", "target": {"incarnation": "runtime", "run": null}}),
        ] {
            assert_eq!(
                exchange(
                    &server,
                    &Access::local(),
                    "POST",
                    &format!("/s/{id}/prompt"),
                    Some(payload.clone())
                )
                .0,
                400,
                "{payload}"
            );
            assert_eq!(
                exchange(
                    &server,
                    &Access::local(),
                    "POST",
                    "/s/unreserved/prompt",
                    Some(payload.clone())
                )
                .0,
                400,
                "{payload}"
            );
        }
        assert_eq!(server.views.lock().unwrap().entries.len(), 1);
        assert!(server.view(&id).unwrap().lock().unwrap().client.is_none());
        assert!(!crate::runtime::socket_path(tmp.path()).unwrap().exists());
    }

    #[test]
    fn busy_browser_settings_survive_eviction_and_listener_shutdown() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "pending", "touch never")])))),
            response(&chat(None)),
        ]);
        let server = entry(tmp.path(), &peer.url);
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        start_view(
            &mut view.lock().unwrap(),
            Task::Prompt("keep working".into()),
        );
        let target = wait_question(&view);
        let (path, terminal) = {
            let state = view.lock().unwrap();
            (
                state.path.clone(),
                Client::open(
                    &state.cfg,
                    &state.path,
                    &state.sessions,
                    None,
                    None,
                    state.clock.clone(),
                )
                .unwrap(),
            )
        };
        drop(view);
        for _ in 0..VIEW_LIMIT {
            server.reserve(None).unwrap();
        }
        let view = server.view(&id).unwrap();
        assert!(
            view.lock().unwrap().client.is_none(),
            "reopened adapters attach lazily"
        );
        for text in ["/name survives the HTTP adapter", "/effort low"] {
            let (status, answer, _) = exchange(
                &server,
                &Access::local(),
                "POST",
                &format!("/s/{id}/prompt"),
                Some(json!({"text": text})),
            );
            assert_eq!(status, 200, "{answer}");
        }
        assert_ne!(
            session::recorded(&path).unwrap().1.unwrap().name.as_deref(),
            Some("survives the HTTP adapter")
        );
        drop(view);
        for _ in 0..VIEW_LIMIT {
            server.reserve(None).unwrap();
        }
        assert!(!server.views.lock().unwrap().entries.contains_key(&id));
        drop(server);
        assert!(
            terminal
                .answer(
                    target["run"].as_u64().unwrap(),
                    target["id"].as_u64().unwrap(),
                    Approval::Deny
                )
                .unwrap()
        );
        let deadline = Instant::now() + HANG;
        loop {
            let update = terminal.poll().unwrap();
            let settings = session::recorded(&path).unwrap().1.unwrap();
            if update.busy.is_none()
                && settings.name.as_deref() == Some("survives the HTTP adapter")
                && settings.effort == Some(Effort::Low)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "accepted browser settings were lost"
            );
            thread::yield_now();
        }
        let log = records(&path.join("conversation.jsonl"));
        assert_eq!(
            log.iter()
                .rev()
                .find(|record| record["type"] == "frame")
                .unwrap()["effort"],
            "low"
        );
        assert!(!tmp.path().join("never").exists());
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn persistent_listener_autostarts_fresh_phone_work_after_all_runtime_views_and_jobs_exit() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({}));
        let first = turn_of(&server, "before runtime exit");
        let old = first
            .iter()
            .find(|event| event["type"] == "control")
            .unwrap()["incarnation"]
            .clone();
        let deadline = Instant::now() + HANG;
        while crate::runtime::socket_path(tmp.path()).unwrap().exists() {
            assert!(
                Instant::now() < deadline,
                "idle HTTP cache kept the runtime attached"
            );
            thread::yield_now();
        }
        let (status, next) =
            server.request("POST", "/prompt", Some(r#"{"text":"/new after exit"}"#));
        assert_eq!(status, 200);
        let destination = next["navigate"].as_str().unwrap();
        let (id, _) = selected(destination).unwrap();
        let receipt = RefCell::new(Value::Null);
        let events = server.stream(
            &format!(
                "GET /s/{id}/events?from=0 HTTP/1.1\r\nhost: {}\r\n\r\n",
                server.host
            ),
            || {
                let (status, accepted) = server.request(
                    "POST",
                    &format!("/s/{id}/prompt"),
                    Some(r#"{"text":"fresh phone task"}"#),
                );
                assert_eq!(status, 200);
                receipt.replace(accepted);
            },
            |_| {},
            |events| count(events, "done") == 1,
        );
        assert_ne!(receipt.borrow()["incarnation"], old);
        assert_eq!(events.last().unwrap()["outcome"], "completed");
        let log = records(
            &tmp.path()
                .join("sessions")
                .join(id)
                .join("conversation.jsonl"),
        );
        assert!(
            log.iter()
                .any(|record| record["message"]["content"] == "fresh phone task")
        );
        assert_eq!(log.last().unwrap()["outcome"], "completed");
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn effort_never_skips_records_the_client_has_not_read() {
        let tmp = tempdir();
        let peer = Peer::start(Vec::new());
        remade(tmp.path(), &peer.url, json!({}), "fixture");
        let config_path = tmp.path().join("config.json");
        let cfg = Config::load(&config_path, None).unwrap();
        let path = tmp.path().join("sessions/one");
        file::create_dir(path.parent().unwrap()).unwrap();
        let (mut log, _) = session::Session::open(&path).unwrap();
        log.start(
            session::Header {
                environment: cfg.profile.environment.clone(),
                created_ms: 0,
            },
            turn::frame(&cfg, &[]),
        )
        .unwrap();
        log.append(Record::Settings(Settings {
            name: None,
            profile: cfg.name.clone(),
            effort: cfg.effort,
            environment: None,
        }))
        .unwrap();
        drop(log);
        let mut serve = View::new(
            cfg,
            &config_path,
            &tmp.path().join("sessions"),
            Some(&path),
            None,
            Clock::test(None),
        )
        .unwrap();
        let (mut log, _) = session::Session::open(&path).unwrap();
        log.load(&cancel::CANCELLED).unwrap();
        log.append(said("unseen terminal prompt")).unwrap();
        let bytes = log.bytes();
        drop(log);
        let mut next = serve.cfg.clone();
        next.set_effort(Effort::Low).unwrap();
        assert_eq!(
            serve.adopt(next.clone()).unwrap_err().name(),
            "SessionChanged"
        );
        assert_eq!(
            session::follow(&path, &cancel::CANCELLED)
                .unwrap()
                .1
                .bytes(),
            bytes
        );
        let events = current(&mut serve);
        assert!(
            events
                .iter()
                .any(|event| event["message"]["content"] == "unseen terminal prompt"),
            "{events:?}"
        );
        serve.applied();
        serve.adopt(next).unwrap();
        assert_eq!(serve.cfg.effort, Some(Effort::Low));
    }

    #[test]
    fn detaching_the_browser_preserves_work_for_a_new_view_to_answer() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "pending", "touch never")])))),
            response(&chat(None)),
        ]);
        remade(tmp.path(), &peer.url, json!({}), "fixture");
        let config = tmp.path().join("config.json");
        let cfg = Config::load(&config, None).unwrap();
        let sessions = tmp.path().join("sessions");
        let mut serve = View::new(
            cfg.clone(),
            &config,
            &sessions,
            None,
            None,
            Clock::test(None),
        )
        .unwrap();
        let path = serve.path.clone();
        start_view(&mut serve, Task::Prompt("wait for approval".into()));
        let deadline = Instant::now() + HANG;
        loop {
            serve.applied();
            if !serve.pending.is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "no approval published");
            thread::yield_now();
        }
        drop(serve);
        assert!(session::busy(&path), "detaching cancelled accepted work");
        let observer = Client::open(&cfg, &path, &sessions, None, None, Clock::test(None)).unwrap();
        let question = observer
            .poll()
            .unwrap()
            .questions
            .pop()
            .expect("pending request survived detach");
        assert!(
            observer
                .answer(question.run, question.id, Approval::Deny)
                .unwrap()
        );
        loop {
            let update = observer.poll().unwrap();
            if update.busy.is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "denied turn did not finish");
            thread::yield_now();
        }
        let log = records(&path.join("conversation.jsonl"));
        assert_eq!(log.last().unwrap()["outcome"], "completed");
        assert!(!tmp.path().join("never").exists());
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn a_completed_runtime_accepts_the_full_next_prompt_without_a_local_queue() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        remade(tmp.path(), &peer.url, json!({}), "fixture");
        let config = tmp.path().join("config.json");
        let cfg = Config::load(&config, None).unwrap();
        let mut serve = View::new(
            cfg,
            &config,
            &tmp.path().join("sessions"),
            None,
            None,
            Clock::test(None),
        )
        .unwrap();
        let path = serve.path.clone();
        let target = observed(&mut serve);
        serve.send("first".into(), &target).unwrap();
        let deadline = Instant::now() + HANG;
        while serve.busy {
            serve.applied();
            assert!(Instant::now() < deadline, "first turn did not finish");
            thread::yield_now();
        }
        let _ = current(&mut serve);
        serve.applied();
        let target = observed(&mut serve);
        serve
            .send("next prompt\nkeep the entire second line".into(), &target)
            .unwrap();
        while serve.busy {
            serve.applied();
            assert!(Instant::now() < deadline, "next turn did not finish");
            thread::yield_now();
        }
        let log = records(&path.join("conversation.jsonl"));
        let prompts: Vec<_> = log
            .iter()
            .filter(|r| r["type"] == "message" && r["message"]["role"] == "user")
            .map(|r| r["message"]["content"].as_str().unwrap())
            .collect();
        assert_eq!(
            prompts,
            ["first", "next prompt\nkeep the entire second line"]
        );
        assert!(!serve.busy);
        assert!(serve.pending.is_empty());
        let entry = Serve::new(
            serve.cfg.clone(),
            &config,
            &tmp.path().join("sessions"),
            None,
            None,
            Clock::test(None),
        )
        .unwrap();
        let fresh = entry.reserve(None).unwrap();
        let fresh = entry.view(&fresh).unwrap();
        let fresh = fresh.lock().unwrap();
        assert!(fresh.client.is_none());
        assert!(!fresh.path.exists());
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn tcp_binds_acquire_only_the_two_standard_loopback_addresses() {
        for address in ["127.0.0.1:0", "[::1]:8790"] {
            local_bind(address.parse().unwrap()).unwrap();
        }
        for address in [
            "127.2.3.4:8790",
            "[::ffff:127.0.0.1]:8790",
            "0.0.0.0:0",
            "192.0.2.1:8790",
            "[::]:8790",
        ] {
            assert_eq!(
                local_bind(address.parse().unwrap()).unwrap_err().name(),
                "NonLoopbackBind"
            );
        }
        assert_eq!(
            local_bind("127.0.0.1:80".parse().unwrap())
                .unwrap_err()
                .name(),
            "InvalidArgument"
        );
    }

    #[test]
    fn protected_backend_requires_the_exact_configured_https_host_and_origin() {
        let access = Access::proxy("https://phone.example:8443").unwrap();
        let request = |host: &str, origin: Option<&str>| {
            let mut headers = vec![
                ("host".into(), host.into()),
                ("content-type".into(), "application/json".into()),
            ];
            if let Some(origin) = origin {
                headers.push(("origin".into(), origin.into()));
            }
            http::Request {
                method: "POST".into(),
                target: "/s/fixture/cancel".into(),
                headers,
                body: b"{}".to_vec(),
            }
        };
        guard_for(
            &access,
            &request("phone.example:8443", Some("https://phone.example:8443")),
        )
        .unwrap();
        assert_eq!(
            guard_for(&access, &request("phone.example:8443", None))
                .unwrap_err()
                .name(),
            "InvalidOrigin"
        );
        let mut navigation = request("phone.example:8443", None);
        navigation.method = "GET".into();
        navigation.target = "/s/fixture/".into();
        guard_for(&access, &navigation).unwrap();
        navigation
            .headers
            .push(("origin".into(), "https://evil.example".into()));
        assert_eq!(
            guard_for(&access, &navigation).unwrap_err().name(),
            "InvalidOrigin"
        );
        for host in [
            "127.0.0.1",
            "localhost",
            "phone.example",
            "phone.example:443",
            "PHONE.example:8443",
            "phone.example:8443.evil",
        ] {
            assert_eq!(
                guard_for(&access, &request(host, None)).unwrap_err().name(),
                "InvalidHost"
            );
        }
        for origin in [
            "http://phone.example:8443",
            "https://phone.example",
            "https://evil.example",
            "null",
            "https://phone.example:8443/",
        ] {
            assert_eq!(
                guard_for(&access, &request("phone.example:8443", Some(origin)))
                    .unwrap_err()
                    .name(),
                "InvalidOrigin"
            );
        }
        for header in ["host", "origin", "content-type", "sec-fetch-site"] {
            let mut duplicate = request("phone.example:8443", Some("https://phone.example:8443"));
            duplicate
                .headers
                .push((header.into(), "same-origin".into()));
            if header == "sec-fetch-site" {
                duplicate
                    .headers
                    .push((header.into(), "same-origin".into()));
            }
            assert_eq!(
                guard_for(&access, &duplicate).unwrap_err().name(),
                "InvalidRequest"
            );
        }
        let mut cross_site = request("phone.example:8443", Some("https://phone.example:8443"));
        cross_site
            .headers
            .push(("sec-fetch-site".into(), "cross-site".into()));
        assert_eq!(
            guard_for(&access, &cross_site).unwrap_err().name(),
            "InvalidOrigin"
        );
        let mut plain = request("phone.example:8443", Some("https://phone.example:8443"));
        plain.headers[1].1 = "text/plain".into();
        assert_eq!(
            guard_for(&access, &plain).unwrap_err().name(),
            "InvalidContentType"
        );
        for origin in [
            "http://phone.example",
            "https://user:pass@phone.example",
            "https://phone.example/path",
            "https://phone.example?x=1",
            "https://phone.example#fragment",
            "https://phone.example/",
            "https://phone.example:443",
        ] {
            assert!(Access::proxy(origin).is_err(), "{origin}");
        }
    }

    #[test]
    fn private_unix_backend_roundtrip_preserves_public_authority_and_finishes_work() {
        use std::os::unix::{fs::MetadataExt, net::UnixStream};
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let server = entry(tmp.path(), &peer.url);
        let id = server.initial.clone();
        let path = tmp.path().join("http.sock");
        let backend = socket::Bound::bind(&path).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&path).unwrap().mode() & 0o7777,
            0o600
        );
        let listener = http::Listener::Unix(backend.listener.try_clone().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let thread = thread::spawn(move || {
            server
                .listen_backend(
                    listener,
                    Access::proxy("https://phone.example").unwrap(),
                    &flag,
                )
                .unwrap()
        });
        let request = |method: &str, endpoint: &str, host: &str, origin: &str, body: &str| {
            let mut stream = UnixStream::connect(&path).unwrap();
            stream.set_read_timeout(Some(HANG)).unwrap();
            let origin = if origin.is_empty() {
                String::new()
            } else {
                format!("origin: {origin}\r\n")
            };
            stream.write_all(format!("{method} /s/{id}/{endpoint} HTTP/1.1\r\nhost: {host}\r\n{origin}content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len()).as_bytes()).unwrap();
            let mut text = String::new();
            stream.read_to_string(&mut text).unwrap();
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
            assert!(head.contains("x-frame-options: DENY"));
            assert!(head.contains("x-content-type-options: nosniff"));
            (
                status,
                serde_json::from_str::<Value>(body).unwrap_or(Value::Null),
            )
        };
        assert_eq!(
            request("GET", "sessions", "localhost", "https://phone.example", "").0,
            403
        );
        assert_eq!(
            request(
                "GET",
                "sessions",
                "phone.example",
                "https://evil.example",
                ""
            )
            .0,
            403
        );
        assert_eq!(
            request(
                "POST",
                "prompt",
                "phone.example",
                "",
                r#"{"text":"missing origin"}"#
            )
            .0,
            403
        );
        assert_eq!(request("GET", "", "phone.example", "", "").0, 200);
        assert!(
            !crate::runtime::socket_path(tmp.path()).unwrap().exists(),
            "rejected ingress or navigation attached to the runtime"
        );
        let (status, state) = request(
            "GET",
            "sessions",
            "phone.example",
            "https://phone.example",
            "",
        );
        assert_eq!(status, 200);
        let payload = json!({"text": "through protected backend", "target": {
            "incarnation": state["incarnation"], "run": state["run"], "seen": state["seen"] }})
        .to_string();
        let (status, accepted) = request(
            "POST",
            "prompt",
            "phone.example",
            "https://phone.example",
            &payload,
        );
        assert_eq!(status, 200);
        assert!(accepted["receipt"]["run"].is_u64());
        let deadline = Instant::now() + HANG;
        loop {
            let (status, state) = request(
                "GET",
                "sessions",
                "phone.example",
                "https://phone.example",
                "",
            );
            assert_eq!(status, 200);
            if state["run"].is_null() {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        let log = records(
            &tmp.path()
                .join("sessions")
                .join(&id)
                .join("conversation.jsonl"),
        );
        assert!(
            log.iter()
                .any(|record| record["message"]["content"] == "through protected backend")
        );
        assert_eq!(log.last().unwrap()["outcome"], "completed");
        stop.store(true, Ordering::Relaxed);
        thread.join().unwrap();
        drop(backend);
        assert!(!path.exists());
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn only_the_exact_nonce_host_and_same_origin_actions_are_accepted() {
        let expected = "lh-fixture.localhost:8790";
        let request = |host: &str| http::Request {
            method: "POST".into(),
            target: "/cancel".into(),
            headers: vec![
                ("host".into(), host.into()),
                ("origin".into(), format!("http://{expected}")),
                ("content-type".into(), "application/json".into()),
            ],
            body: Vec::new(),
        };
        assert!(guard(&request(expected)).is_ok());
        for host in [
            "",
            "127.0.0.1:8790",
            "localhost:8790",
            "[::1]:8790",
            "lh-other.localhost:8790",
            "lh-fixture.localhost",
            "lh-fixture.localhost:8791",
            "lh-fixture.localhost.:8790",
            "evil.test",
        ] {
            assert_eq!(
                guard(&request(host)).unwrap_err().name(),
                "InvalidHost",
                "{host}"
            );
        }
        let mut missing = request(expected);
        missing.headers.remove(0);
        assert_eq!(guard(&missing).unwrap_err().name(), "InvalidHost");
        let mut missing = request(expected);
        missing.headers.remove(1);
        assert_eq!(guard(&missing).unwrap_err().name(), "InvalidOrigin");
        for (key, value, accepted) in [
            ("origin", "http://lh-fixture.localhost:8790", true),
            ("origin", "http://localhost:8790", false),
            ("origin", "http://127.0.0.1:8790", false),
            ("origin", "https://lh-fixture.localhost:8790", false),
            ("origin", "null", false),
            ("sec-fetch-site", "same-origin", true),
            ("sec-fetch-site", "same-site", false),
            ("sec-fetch-site", "cross-site", false),
            ("sec-fetch-site", "none", false),
        ] {
            let mut req = request(expected);
            if key == "origin" {
                req.headers[1].1 = value.into();
            } else {
                req.headers.push((key.into(), value.into()));
            }
            assert_eq!(guard(&req).is_ok(), accepted, "{key}: {value}");
        }
        for key in ["host", "origin", "sec-fetch-site", "content-type"] {
            let mut req = request(expected);
            req.headers.push((key.into(), "one".into()));
            req.headers.push((key.into(), "two".into()));
            assert_eq!(guard(&req).unwrap_err().name(), "InvalidRequest", "{key}");
        }
        let mut req = request(expected);
        req.method = "GET".into();
        req.target = "/".into();
        req.headers.remove(1);
        req.headers
            .push(("sec-fetch-site".into(), "cross-site".into()));
        assert!(
            guard(&req).is_ok(),
            "navigation may omit Origin, never exact Host"
        );
        for path in ["/events", "/sessions", "/artifact/tool-0.bin"] {
            req.target = path.into();
            assert_eq!(guard(&req).unwrap_err().name(), "InvalidOrigin", "{path}");
        }
    }

    #[test]
    fn every_route_checks_the_host_and_every_post_requires_json() {
        let tmp = tempdir();
        let peer = Peer::start(Vec::new());
        let server = server(tmp.path(), &peer.url, json!({}));
        for (method, path) in [
            ("GET", "/"),
            ("GET", "/sessions"),
            ("GET", "/events"),
            ("POST", "/prompt"),
            ("POST", "/answer"),
            ("POST", "/cancel"),
        ] {
            let (status, body) = server.raw(&format!(
                "{method} {path} HTTP/1.1\r\nhost: evil.test\r\ncontent-length: 0\r\n\r\n"
            ));
            assert_eq!(status, 403, "{path}: {body}");
            assert_eq!(body["error"], "InvalidHost");
        }
        for path in ["/prompt", "/answer", "/cancel"] {
            for kind in [
                "text/plain",
                "application/x-www-form-urlencoded",
                "multipart/form-data",
            ] {
                let (status, body) = server.raw(&format!("POST {path} HTTP/1.1\r\nhost: {}\r\norigin: http://{}\r\ncontent-type: {kind}\r\ncontent-length: 0\r\n\r\n", server.host, server.host));
                assert_eq!(status, 400, "{path}: {kind}");
                assert_eq!(body["error"], "InvalidContentType");
            }
            let (status, body) = server.raw(&format!("POST {path} HTTP/1.1\r\nhost: {}\r\norigin: http://evil.test\r\ncontent-type: application/json\r\ncontent-length: 0\r\n\r\n", server.host));
            assert_eq!(status, 403, "{path}: {body}");
        }
        let (status, body) = server.request("POST", "/cancel", None);
        assert_eq!(status, 400);
        assert_eq!(body["error"], "InvalidJson");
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
            .write_all(
                format!(
                    "GET /s/{}/ HTTP/1.1\r\nhost: {}\r\n\r\n",
                    server.id, server.host
                )
                .as_bytes(),
            )
            .unwrap();
        let mut page = String::new();
        stream.read_to_string(&mut page).unwrap();
        assert!(
            page.contains("new TextDecoder") && !page.contains("new EventSource"),
            "the authenticated streaming client, not something else"
        );
        assert!(page.contains("/events"), "{page}");
        assert!(page.contains("content-security-policy: frame-ancestors 'none'"));
        assert!(page.contains("x-frame-options: DENY"));
        assert!(page.contains("x-content-type-options: nosniff"));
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
            server.request("GET", "/artifact/tool-.bin", None).0,
        ] {
            assert!(
                status == 404 || status == 405,
                "a request lh does not answer: {status}"
            );
        }
        assert_eq!(
            server
                .request("GET", "/artifact/../conversation.jsonl", None)
                .0,
            400,
            "session paths reject traversal before artifact lookup"
        );
        // A body another origin could send without a preflight is refused.
        let (status, body) = server.raw(&format!(
            "POST /prompt HTTP/1.1\r\nhost: {}\r\norigin: http://{}\r\ncontent-type: text/plain\r\n\
             content-length: 16\r\nconnection: close\r\n\r\n{{\"text\":\"hello\"}}",
            server.host, server.host,
        ));
        assert_eq!(status, 400);
        assert_eq!(body["error"], "InvalidContentType");
        let (status, body) = server.request("POST", "/prompt", Some("{}"));
        assert_eq!(status, 400);
        assert_eq!(body["error"], "InvalidJson");
    }

    #[test]
    fn a_prompt_runs_a_turn_and_the_stream_reports_it() {
        let tmp = tempdir();
        let (ready, reached) = std::sync::mpsc::channel();
        let (release, waiting) = std::sync::mpsc::channel();
        let peer = Peer::serve(1, move |_, stream| {
            ready.send(()).unwrap();
            waiting.recv_timeout(HANG).unwrap();
            let _ = stream.write_all(&response(&chat(None)));
        });
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let released = std::sync::atomic::AtomicBool::new(false);
        let events = server.events(
            || {
                let (status, body) = server.request("POST", "/prompt", Some(r#"{"text":"hello"}"#));
                assert_eq!(status, 200);
                assert_eq!(body["reload"], false);
                reached.recv_timeout(HANG).unwrap();
            },
            |events| {
                // The turn is held at the model, so what the stream reports
                // before the reply is what a client sees while it runs.
                if events.iter().any(|event| event["type"] == "requested")
                    && !released.swap(true, Ordering::Relaxed)
                {
                    release.send(()).unwrap();
                }
            },
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        assert_eq!(count(&events, "requested"), 1, "{events:?}");
        assert_eq!(count(&events, "generating"), 1, "{events:?}");
        let text: String = (events.iter())
            .filter(|event| event["type"] == "text")
            .map(|event| event["content"].as_str().unwrap())
            .collect();
        assert_eq!(text, "finished", "{events:?}");
        let done = (events.iter())
            .find(|event| event["type"] == "done")
            .expect("a done record");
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
        // A place is the launcher's, not the session's: no directory is listed.
        assert!(list["sessions"][0].get("cwd").is_none(), "{list}");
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
                        let body = answer_body(event, "allow");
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
        let (status, output) = server.raw(&format!(
            "GET /s/{}/artifact/tool-0.bin HTTP/1.1\r\nhost: {}\r\n\r\n",
            server.id, server.host
        ));
        assert_eq!(status, 200);
        assert_eq!(output, Value::Null, "the output is text, not JSON");
    }

    #[test]
    fn answers_are_once_only_and_never_apply_to_the_next_turn() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(
                0,
                "first",
                &format!("touch {}/first", tmp.path().display())
            )])))),
            response(&chat(None)),
            response(&chat(Some(json!([call(0, "second", "touch never")])))),
            response(&chat(None)),
        ]);
        let server = server(tmp.path(), &peer.url, json!({}));
        let first = RefCell::new(Value::Null);
        server.events(
            || {
                assert_eq!(
                    server
                        .request("POST", "/prompt", Some(r#"{"text":"first"}"#))
                        .0,
                    200
                );
            },
            |events| {
                if let Some(event) = events.last().filter(|event| event["type"] == "approval") {
                    first.replace(event.clone());
                    let body = answer_body(event, "allow");
                    assert_eq!(server.request("POST", "/answer", Some(&body)).1["ok"], true);
                    assert_eq!(
                        server.request("POST", "/answer", Some(&body)).1["ok"],
                        false
                    );
                }
            },
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        assert!(tmp.path().join("first").is_file());
        let first = first.into_inner();
        assert!(first["id"].is_u64());
        let second = Cell::new(None);
        server.events(
            || {
                assert_eq!(
                    server
                        .request("POST", "/prompt", Some(r#"{"text":"second"}"#))
                        .0,
                    200
                );
            },
            |events| {
                if let Some(event) = events.last().filter(|event| event["type"] == "approval") {
                    let id = event["id"].as_u64().unwrap();
                    second.set(Some(id));
                    assert_ne!(id, first["id"].as_u64().unwrap());
                    let stale = answer_body(&first, "allow");
                    assert_eq!(
                        server.request("POST", "/answer", Some(&stale)).1["ok"],
                        false
                    );
                    assert!(!tmp.path().join("never").exists());
                    let deny = answer_body(event, "deny");
                    assert_eq!(server.request("POST", "/answer", Some(&deny)).1["ok"], true);
                }
            },
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        assert!(second.get().is_some());
        assert!(!tmp.path().join("never").exists());
        assert_eq!(peer.finish().len(), 4);
    }

    #[test]
    fn the_browser_answers_a_terminal_started_turn_and_queues_in_the_same_runtime() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(
                0,
                "shared",
                &format!("touch {}/approved", tmp.path().display())
            )])))),
            response(&chat(None)),
        ]);
        let server = server(tmp.path(), &peer.url, json!({}));
        // No browser views or jobs exist: foreground serve still holds a
        // reachable runtime view, and this independently opened terminal
        // client can start work in its selected session.
        let terminal = server.other_view();
        let receipt = terminal
            .start(Task::Prompt("from terminal".into()), Some(0))
            .unwrap();
        let acted = Cell::new(false);
        let queued = "from browser\nkeep the full queued prompt";
        let events = server.events(
            || {},
            |events| {
                let Some(event) = events.last().filter(|event| event["type"] == "approval") else { return; };
                if acted.replace(true) { return; }
                assert_eq!(event["incarnation"], terminal.incarnation);
                assert_eq!(event["run"], receipt.run);
                let id = event["id"].as_u64().unwrap();
                let run = event["run"].as_u64().unwrap();
                let incarnation = event["incarnation"].as_str().unwrap();
                // Missing/malformed fields are rejected before permission
                // or cancellation, even with a live matching question.
                for payload in [
                    json!({"id": id, "choice": "allow"}),
                    json!({"incarnation": incarnation, "id": id, "choice": "allow"}),
                    json!({"incarnation": incarnation, "run": run, "choice": "allow"}),
                    json!({"incarnation": incarnation, "run": run, "id": id}),
                    json!({"incarnation": incarnation, "run": run, "id": id, "choice": "always"}),
                    json!({"incarnation": incarnation, "run": "wrong", "id": id, "choice": "allow"}),
                ] {
                    assert_eq!(server.request("POST", "/answer", Some(&payload.to_string())).0, 400);
                }
                for payload in [
                    json!({}), json!({"incarnation": incarnation}), json!({"run": run}),
                    json!({"incarnation": incarnation, "run": null}),
                    json!({"incarnation": incarnation, "run": 0}),
                ] {
                    assert_eq!(server.request("POST", "/cancel", Some(&payload.to_string())).0, 400);
                }
                let still_waiting = terminal.poll().unwrap();
                assert_eq!(still_waiting.busy, Some(run));
                assert_eq!(still_waiting.questions.len(), 1);
                assert!(!tmp.path().join("approved").exists());
                let target = server.target();
                assert_eq!(target["run"], run);
                assert_eq!(target["incarnation"], incarnation);
                let (status, accepted) = server.request("POST", "/prompt", Some(&json!({"text": queued}).to_string()));
                assert_eq!(status, 200);
                assert_eq!(accepted["receipt"]["queued"], true);
                assert_eq!(accepted["receipt"]["run"], run);
                assert_eq!(accepted["incarnation"], incarnation);
                // Reused approval ids are harmless across incarnations,
                // and a right id with the wrong run is never retargeted.
                for payload in [
                    json!({"incarnation": "previous-runtime", "run": run, "id": id, "choice": "allow"}),
                    json!({"incarnation": incarnation, "run": run + 1, "id": id, "choice": "allow"}),
                ] {
                    let (status, answer) = server.request("POST", "/answer", Some(&payload.to_string()));
                    assert_eq!(status, 200);
                    assert_eq!(answer["ok"], false);
                }
                assert!(!tmp.path().join("approved").exists());
                assert_eq!(server.request("POST", "/answer", Some(&answer_body(event, "allow"))).1["ok"], true);
            },
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        assert!(acted.get());
        assert!(tmp.path().join("approved").is_file());
        let log = server.log();
        let prompts: Vec<_> = log
            .iter()
            .filter(|record| record["type"] == "message" && record["message"]["role"] == "user")
            .map(|record| record["message"]["content"].as_str().unwrap())
            .collect();
        assert_eq!(prompts, ["from terminal", queued]);
        assert!(
            log.iter()
                .any(|record| record["type"] == "policy" && record["approval"] == "allow_once")
        );
        assert_eq!(count(&events, "started"), 1);
        assert_eq!(count(&events, "done"), 1);
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "message"
                    && event["message"]["role"] == "assistant"
                    && event["message"]["content"] == "finished")
                .count(),
            1
        );
        assert_eq!(events.last().unwrap()["outcome"], "completed");
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn an_approval_answered_in_another_runtime_view_is_resolved_live() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "shared", "touch never")])))),
            response(&chat(None)),
        ]);
        let server = server(tmp.path(), &peer.url, json!({}));
        let terminal = server.other_view();
        let receipt = terminal
            .start(Task::Prompt("terminal approval".into()), Some(0))
            .unwrap();
        let answered = Cell::new(None);
        let events = server.events(
            || {},
            |events| {
                if let Some(event) = events.last().filter(|event| event["type"] == "approval") {
                    if answered.get().is_some() {
                        return;
                    }
                    let id = event["id"].as_u64().unwrap();
                    let question = terminal
                        .poll()
                        .unwrap()
                        .questions
                        .pop()
                        .expect("same shared request");
                    assert_eq!((question.run, question.id), (receipt.run, id));
                    assert!(terminal.answer(question.run, id, Approval::Deny).unwrap());
                    answered.set(Some(id));
                }
            },
            |events| {
                events.iter().any(|event| event["type"] == "done")
                    && events.iter().any(|event| event["type"] == "resolved")
            },
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "resolved" && event["id"].as_u64() == answered.get())
        );
        assert!(!tmp.path().join("never").exists());
        assert!(
            server
                .log()
                .iter()
                .any(|record| record["type"] == "policy" && record["approval"] == "deny")
        );
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn browser_cancellation_targets_the_terminal_run_and_cannot_stop_its_successor() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(0, "first", "touch never-first")])))),
            response(&chat(Some(json!([call(
                0,
                "second",
                "touch never-second"
            )])))),
        ]);
        let server = server(tmp.path(), &peer.url, json!({}));
        let terminal = server.other_view();
        let first = terminal
            .start(Task::Prompt("first terminal turn".into()), Some(0))
            .unwrap();
        let stale = json!({"incarnation": terminal.incarnation, "run": first.run});
        let cancelled = Cell::new(false);
        let events = server.events(
            || {},
            |events| {
                if !cancelled.get()
                    && events
                        .last()
                        .is_some_and(|event| event["type"] == "approval")
                {
                    assert_eq!(
                        server
                            .request("POST", "/cancel", Some(&stale.to_string()))
                            .1["ok"],
                        true
                    );
                    cancelled.set(true);
                }
            },
            |events| {
                events.iter().any(|event| event["type"] == "done")
                    && events.iter().any(|event| event["type"] == "resolved")
            },
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "done" && event["error"] == "Cancelled")
        );
        assert_eq!(terminal.poll().unwrap().busy, None);
        let second = terminal
            .start(Task::Prompt("second terminal turn".into()), None)
            .unwrap();
        assert_ne!(first.run, second.run);
        let cancelled = Cell::new(false);
        let events = server.events(
            || {},
            |events| {
                let Some(event) = events.last().filter(|event| event["type"] == "approval") else {
                    return;
                };
                if cancelled.replace(true) {
                    return;
                }
                assert_eq!(event["run"], second.run);
                assert_eq!(
                    server
                        .request("POST", "/cancel", Some(&stale.to_string()))
                        .1["ok"],
                    false
                );
                let wrong_runtime = json!({"incarnation": "previous-runtime", "run": second.run});
                assert_eq!(
                    server
                        .request("POST", "/cancel", Some(&wrong_runtime.to_string()))
                        .1["ok"],
                    false
                );
                assert_eq!(terminal.poll().unwrap().busy, Some(second.run));
                let target = json!({"incarnation": event["incarnation"], "run": event["run"]});
                assert_eq!(
                    server
                        .request("POST", "/cancel", Some(&target.to_string()))
                        .1["ok"],
                    true
                );
            },
            |events| {
                events.iter().any(|event| event["type"] == "done")
                    && events.iter().any(|event| event["type"] == "resolved")
            },
        );
        assert!(
            events
                .iter()
                .any(|event| event["type"] == "done" && event["error"] == "Cancelled")
        );
        assert!(!tmp.path().join("never-first").exists());
        assert!(!tmp.path().join("never-second").exists());
        let log = server.log();
        assert_eq!(
            log.iter()
                .filter(|record| record["type"] == "done" && record["error"] == "Cancelled")
                .count(),
            2
        );
        let tools: Vec<_> = log
            .iter()
            .filter(|record| record["type"] == "message" && record["message"]["role"] == "tool")
            .collect();
        assert_eq!(tools.len(), 2);
        assert!(
            tools
                .iter()
                .all(|record| record["message"]["result"]["status"] == "skipped")
        );
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn an_unanswered_shared_approval_waits_for_explicit_cancellation() {
        let tmp = tempdir();
        let calls = json!([call(0, "call-1", "echo never")]);
        let peer = Peer::start(vec![response(&chat(Some(calls)))]);
        let server = start(tmp.path(), &peer.url, json!({}));
        let cancelled = Cell::new(false);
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
                if !cancelled.get() && events.iter().any(|event| event["type"] == "approval") {
                    server.clock.advance(Duration::from_secs(3600));
                    let target = server.target().to_string();
                    let (_, body) = server.request("POST", "/cancel", Some(&target));
                    assert_eq!(body["ok"], true, "a browser deadline cancelled shared work");
                    cancelled.set(true);
                }
            },
            |events| events.iter().any(|event| event["type"] == "done"),
        );
        assert!(
            events.iter().any(|event| event["type"] == "approval"),
            "{events:?}"
        );
        let done = (events.iter())
            .find(|event| event["type"] == "done")
            .expect("a done record");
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
        let (release, waiting) = std::sync::mpsc::channel();
        let mut first = true;
        let peer = Peer::serve(2, move |_, stream| {
            // Hold the first request until the observed-run follow-up is
            // accepted; timing cannot turn this into an idle submission.
            if std::mem::replace(&mut first, false) {
                waiting.recv_timeout(HANG).unwrap();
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
                release.send(()).unwrap();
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
        let (ready, received) = std::sync::mpsc::channel();
        let (release, waiting) = std::sync::mpsc::channel();
        let peer = Peer::serve(1, move |_, stream| {
            ready.send(()).unwrap();
            waiting.recv_timeout(HANG).unwrap();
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
                    received.recv_timeout(HANG).unwrap();
                    assert_eq!(
                        server
                            .request("POST", "/prompt", Some(r#"{"text":"second"}"#))
                            .0,
                        200
                    );
                    let target = server.target().to_string();
                    let (_, body) = server.request("POST", "/cancel", Some(&target));
                    assert_eq!(body["ok"], true);
                    release.send(()).unwrap();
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
                    .any(|event| event["type"] == "returned" && event["text"] == "second");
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
                || {
                    let (status, answer) = server.request("POST", "/prompt", Some(&body));
                    assert_eq!(status, 200, "{answer}");
                },
                |_| {},
                |events| events.iter().any(|event| event["type"] == "done"),
            )
        };
        // The first turn is the one that makes the session.
        assert_eq!(turn("hello").last().unwrap()["outcome"], "completed");
        // Changing effort records the settings and a new request frame.
        let before = server.log().len();
        let (status, body) = server.request("POST", "/prompt", Some(r#"{"text":"/effort low"}"#));
        assert_eq!(status, 200);
        assert_eq!(body["reload"], true);
        let log = server.log();
        assert!(log.len() > before, "the frame was recorded");
        assert_eq!(
            log[before..]
                .iter()
                .filter(|record| record["type"] == "settings")
                .count(),
            1
        );
        let events = turn("again");
        assert_eq!(events.last().unwrap()["outcome"], "completed", "{events:?}");
    }

    #[test]
    fn the_browser_cannot_change_profile_directly_or_through_a_session() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({}));
        turn_of(&server, "hello");
        let current = server.log();
        let other = server.dir.join("sessions/other");
        file::create_dir(&other).unwrap();
        std::fs::copy(
            server.session().join("conversation.jsonl"),
            other.join("conversation.jsonl"),
        )
        .unwrap();
        let (mut view, _) = session::Session::open(&other).unwrap();
        view.load(&cancel::CANCELLED).unwrap();
        view.append(Record::Settings(Settings {
            name: None,
            profile: "other".into(),
            effort: None,
            environment: None,
        }))
        .unwrap();
        drop(view);
        let path = tmp.path().join("config.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["profiles"]["other"] = config["profiles"]["fixture"].clone();
        write(&path, config.clone());
        for text in ["/profile fixture", "/profile other", "/session other"] {
            let (status, body) =
                server.request("POST", "/prompt", Some(&json!({"text": text}).to_string()));
            assert_eq!(status, 400, "{text}: {body}");
            let expected = if text.starts_with("/session") {
                "SessionProfileMismatch"
            } else {
                "UnsupportedCommand"
            };
            assert_eq!(body["error"], expected);
            assert_eq!(server.log(), current, "{text} changed the log");
        }
        config["profiles"].as_object_mut().unwrap().remove("other");
        write(&path, config);
        let (status, body) =
            server.request("POST", "/prompt", Some(r#"{"text":"/session other"}"#));
        assert_eq!(status, 400);
        assert_eq!(body["error"], "SessionProfileMismatch");
        let (_, list) = server.request("GET", "/sessions", None);
        assert_ne!(list["current"], "other");
    }

    #[test]
    fn a_command_runs_and_says_what_it_did() {
        let tmp = tempdir();
        let peer = Peer::start(Vec::new());
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let (status, body) = server.request("POST", "/prompt", Some(r#"{"text":"/name plan"}"#));
        assert_eq!(status, 200);
        assert_eq!(body["reload"], true);
        let (status, body) = server.request("POST", "/prompt", Some(r#"{"text":"/help"}"#));
        assert_eq!(status, 200);
        assert_eq!(body["reload"], false);
        for (line, name) in [
            ("/bogus", "UnknownCommand"),
            ("/q", "UnsupportedCommand"),
            ("/profile fixture", "UnsupportedCommand"),
            ("/remove", "UnsupportedCommand"),
            // An editor belongs to the terminal lh runs in, not to a browser.
            ("/environment", "EditorUnavailable"),
        ] {
            let (status, body) =
                server.request("POST", "/prompt", Some(&json!({"text": line}).to_string()));
            assert_eq!(status, 400, "{line}");
            assert_eq!(body["error"], name);
        }
        // A command that cannot work yet says which.
        let (status, body) = server.request("POST", "/prompt", Some(r#"{"text":"/rewind 1"}"#));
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
            environment: None,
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
            || {
                let (status, answer) = server.request("POST", "/prompt", Some(&body));
                assert_eq!(status, 200, "{answer}");
            },
            |_| {},
            |events| {
                events.iter().any(|event| event["type"] == "done")
                    && events
                        .last()
                        .is_some_and(|event| event["type"] == "control")
            },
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
        let done = (events.iter())
            .find(|event| event["type"] == "done")
            .expect("a done record");
        assert_eq!(done["outcome"], "completed", "{events:?}");
    }

    #[test]
    fn a_prompt_the_client_has_not_read_the_log_for_is_refused() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let server = entry(tmp.path(), &peer.url);
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        let terminal = {
            let mut state = view.lock().unwrap();
            state.connected().unwrap();
            Client::open(
                &state.cfg,
                &state.path,
                &state.sessions,
                None,
                None,
                state.clock.clone(),
            )
            .unwrap()
        };
        let first = {
            let mut state = view.lock().unwrap();
            let target = observed(&mut state);
            state.send("hello".into(), &target).unwrap()
        };
        assert_eq!(
            wait_finished(&terminal, first.run).outcome,
            Some(session::Outcome::Completed)
        );
        wait_idle(&view);
        let (target, path) = {
            let mut state = view.lock().unwrap();
            let _ = current(&mut state);
            let target = observed(&mut state);
            (
                json!({"incarnation": target.incarnation, "run": target.run, "seen": target.seen}),
                state.path.clone(),
            )
        };
        let (mut log, _) = session::Session::open(&path).unwrap();
        log.load(&cancel::CANCELLED).unwrap();
        log.append(said("from the terminal")).unwrap();
        drop(log);
        let before = std::fs::read(path.join("conversation.jsonl")).unwrap();
        // Deterministically reproduce a client that reads the log after
        // another view wrote it, without waiting for idle expiry.
        view.lock().unwrap().follow();
        let (status, accepted, _) = exchange(
            &server,
            &Access::local(),
            "POST",
            &format!("/s/{id}/prompt"),
            Some(json!({"text": "mine", "target": target})),
        );
        assert_eq!(status, 200, "{accepted}");
        let failed_run = accepted["receipt"]["run"].as_u64().unwrap();
        assert_ne!(failed_run, first.run);
        let finished = wait_finished(&terminal, failed_run);
        assert_eq!(finished.error.as_deref(), Some("SessionChanged"));
        assert!(!finished.recorded);
        wait_idle(&view);
        let mut state = view.lock().unwrap();
        let refused = current(&mut state);
        assert_eq!(asked(&refused), ["hello", "from the terminal"]);
        let failed = refused
            .iter()
            .position(|event| event["type"] == "done" && event["error"] == "SessionChanged")
            .unwrap();
        let unseen = refused
            .iter()
            .position(|event| event["message"]["content"] == "from the terminal")
            .unwrap();
        assert!(failed > unseen, "{refused:?}");
        assert_eq!(
            refused
                .iter()
                .filter(|event| event["error"] == "SessionChanged")
                .count(),
            1
        );
        assert_eq!(
            std::fs::read(path.join("conversation.jsonl")).unwrap(),
            before
        );
        // Only an explicit observation of the delivered log permits retry.
        let _ = current(&mut state);
        let target = observed(&mut state);
        let receipt = state.send("mine".into(), &target).unwrap();
        drop(state);
        assert_eq!(
            wait_finished(&terminal, receipt.run).outcome,
            Some(session::Outcome::Completed)
        );
        wait_idle(&view);
        assert_eq!(peer.finish().len(), 2);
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
        // Observe authority exit without upgrading the adapter's weak Arc:
        // even a short-lived upgrade can repeatedly coincide with the idle
        // tick and itself prevent the detach this assertion is waiting for.
        let deadline = Instant::now() + HANG;
        while crate::runtime::socket_path(tmp.path()).unwrap().exists() {
            assert!(
                Instant::now() < deadline,
                "idle browser kept the authority attached"
            );
            thread::yield_now();
        }
        {
            let view = server.view.upgrade().unwrap();
            let state = view.lock().unwrap();
            assert!(state.client.is_none() && !state.busy);
        }
        let admission = RefCell::new(Value::Null);
        let snapshot = Cell::new(0);
        let second = server.events(
            || {},
            |events| {
                let control = events.last().unwrap();
                if !admission.borrow().is_null() || control["type"] != "control" || !control["run"].is_null() {
                    return;
                }
                // A client that resumes reads only what came after the
                // cursor it named: the session's own records are not sent
                // again, and nothing was replaced.
                assert_eq!(count(events, "reset"), 0, "{events:?}");
                {
                    let view = server.view.upgrade().unwrap();
                    let state = view.lock().unwrap();
                    assert!(state.client.is_some(), "SSE did not reattach");
                }
                snapshot.set(events.len());
                let (status, accepted) = server.request("POST", "/prompt", Some(&json!({
                    "text": "again",
                    "target": {"incarnation": control["incarnation"], "run": null, "seen": control["seen"]},
                }).to_string()));
                assert_eq!(status, 200, "{accepted}");
                assert_eq!(accepted["receipt"]["queued"], false);
                admission.replace(accepted);
            },
            |events| {
                let accepted = admission.borrow();
                let Some(run) = accepted["receipt"]["run"].as_u64() else { return false; };
                let live = &events[snapshot.get()..];
                let targeted = live.iter().position(|event| event["type"] == "control"
                    && event["incarnation"] == accepted["incarnation"] && event["run"] == run);
                let prompt = live.iter().position(|event| event["type"] == "message"
                    && event["message"]["role"] == "user" && event["message"]["content"] == "again");
                targeted.zip(prompt).is_some_and(|(targeted, prompt)| targeted < prompt
                    && live[prompt + 1..].iter().any(|event| event["type"] == "done")
                    && live.last().is_some_and(|event| event["type"] == "control"
                        && event["incarnation"] == accepted["incarnation"] && event["run"].is_null()))
            },
        );
        assert_eq!(count(&second, "reset"), 0, "{second:?}");
        assert_eq!(count(&second, "started"), 1, "{second:?}");
        assert_eq!(count(&second, "done"), 1, "{second:?}");
        assert_eq!(asked(&second), ["again"], "{second:?}");
        let live = &second[snapshot.get()..];
        assert_eq!(count(live, "started"), 1, "{live:?}");
        assert_eq!(count(live, "done"), 1, "{live:?}");
        assert_eq!(asked(live), ["again"], "{live:?}");
        assert_eq!(
            live.iter()
                .filter(|event| event["type"] == "message"
                    && event["message"]["role"] == "assistant"
                    && event["message"]["content"] == "finished")
                .count(),
            1
        );
        assert_eq!(
            live.iter().find(|event| event["type"] == "done").unwrap()["outcome"],
            "completed"
        );
        // Idle follow must not append the already-published current records
        // a second time. Poll/follow explicitly instead of waiting on a clock.
        {
            let view = server.view.upgrade().unwrap();
            let mut state = view.lock().unwrap();
            let cursor = Cursor::parse(Some(server.at.borrow().as_str())).unwrap();
            let mut reading = Reading::new(cursor);
            state.applied();
            state.follow();
            let extra = read(&mut state, &mut reading);
            assert!(
                extra.iter().all(|event| !matches!(
                    serde_json::from_value::<Event>(event.clone()).unwrap(),
                    Event::Record(_)
                )),
                "records repeated after completion: {extra:?}"
            );
        }
        let log = server.log();
        assert_eq!(count(&log, "started"), 2);
        assert_eq!(count(&log, "done"), 2);
        assert_eq!(asked(&log), ["hello", "again"]);
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn a_client_that_reconnects_resumes_where_it_stopped() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        // Exercise transport reconnect within a retained adapter. Idle
        // eviction/reattachment legitimately resets history and is covered
        // separately; keep it out of this exact-cursor assertion.
        let _adapter = server.view.upgrade().unwrap();
        turn_of(&server, "hello");
        let mut view = viewer(&server);
        let first = server.events(
            || view.append(said("one")).unwrap(),
            |_| {},
            |events| count(events, "message") == 1,
        );
        assert_eq!(count(&first, "reset"), 0, "{first:?}");
        assert_eq!(asked(&first), ["one"]);
        let last = server.at.borrow().clone();
        // Another view appends while nothing reads; the client comes back
        // with the id of the last event it read, and reads only what came
        // after it.
        view.append(said("two")).unwrap();
        let second = server.resumed(&last, |_| {}, |events| count(events, "message") == 1);
        assert_eq!(count(&second, "reset"), 0, "{second:?}");
        assert_eq!(asked(&second), ["two"], "{second:?}");
    }
}
