//! `lh serve` gives session-qualified browser views over local HTTP, or over a
//! private Unix backend for a same-host authenticated TLS proxy. It is a
//! persistent browser entry into the same local authority the terminal uses.
//! Loopback TCP requires a per-start private-file capability, and external
//! authenticated HTTPS ingress uses the private Unix backend.
#![deny(unreachable_pub, clippy::pub_use)]
mod http;
mod local;
mod socket;

use lh_core::authority::{Failure, Receipt, Returned};
use lh_core::error::{Error, Result};
use lh_core::event::Task;
use lh_core::{argv::Argv, lock};
use lh_host::client::{Admit, Client, Stop};
use lh_host::view;
use lh_host::{
    cancel,
    clock::{Clock, Wake},
    config::Config,
    file, session,
};

use http::Stream;
use lh_core::authority::Question;
use lh_core::{
    command::{self, Aliases, Command},
    conversation::PROMPT_LIMIT,
    json,
};
use lh_core::{
    event::{AuthorityEvent, Cursor as WireCursor, Snapshot},
    wire::{Failed, Recorded, RecordedSettings, redact},
};
use lh_core::{policy::Approval, record::Record, record::Settings, wire::Effort};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    io::Write,
    net::SocketAddr,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// The port `serve` listens on without `--port`.
pub const PORT: u16 = 8790;
/// The maximum whole artifact body. A larger artifact is refused, never clipped.
const ARTIFACT_LIMIT: usize = 16 * 1024 * 1024;
/// The transient notes one view keeps for the clients that read after them.
const NOTE_COUNT: usize = 64;
/// Warnings one view keeps: the authority's own memory, bounded the same way.
const WARNING_COUNT: usize = 256;
/// `/` is the capability hop. It carries only the session id, and its script moves
/// the fragment capability to the session page, which strips it there.
const BOOT: &str = r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="lh-session" content="@SESSION@">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>lh</title>
<body>
<p>opening the session…</p>
<script type="module" src="@ASSETS@/boot.mjs"></script>
</body>
</html>
"#;
/// The page the portable core runs in, at `/s/ID/` and `/s/ID/app.html`. It has no
/// inline script and no inline style, so its policy admits only this origin's files.
const APP_PAGE: &str = "app.html";
const APP: &str = r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="lh-access" content="capability">
<meta name="lh-program" content="@PROGRAM@">
<meta name="lh-title" content="@TITLE@">
<meta name="lh-version" content="@VERSION@">
<meta name="lh-unavailable" content="@UNAVAILABLE@">
<meta name="viewport" content="width=device-width, initial-scale=1, interactive-widget=resizes-content">
<title>lh</title>
<link rel="stylesheet" href="@ASSETS@/lh.css">
<body>
<div id="lh"></div>
<noscript>this page needs JavaScript: the session is a document the browser draws.</noscript>
<script type="module" src="@ASSETS@/app.mjs"></script>
</body>
</html>
"#;
/// The meta a page reads to know how it is authorized: a local listener hands the tab
/// a capability, and a proxy leaves authorization to itself.
const ACCESS_META_CAPABILITY: &str = "name=\"lh-access\" content=\"capability\"";
const ACCESS_META_PROXY: &str = "name=\"lh-access\" content=\"proxy\"";
/// The browser bundle: the page's controller and the modules it imports, served at
/// the origin root so every session's page loads one copy.
const APP_JS: &str = include_str!("../../../web/app.mjs");
/// The transcript's painter: logical rows in, elements out.
const DOCUMENT_JS: &str = include_str!("../../../web/document.mjs");
/// The composer: one textarea, one diff, one edit.
const COMPOSER_JS: &str = include_str!("../../../web/composer.mjs");
/// `/`: the capability hop from the startup link to the session's page.
const BOOT_JS: &str = include_str!("../../../web/boot.mjs");
const TRANSPORT_JS: &str = include_str!("../../../web/transport.mjs");
/// The browser bundle holds the C ABI wrapper, the renderer an embedding host names,
/// and one stylesheet for the page.
const LH_JS: &str = include_str!("../../../web/lh.mjs");
const JSON_JS: &str = include_str!("../../../web/json.mjs");
const LH_CSS: &str = include_str!("../../../web/lh.css");
/// The WebAssembly client this build embeds. Distribution selects a checked artifact
/// through `LH_WASM`, and only an absent optional local artifact may omit it.
// One storage owner across bundle hashing and serving, not a const whose
// materializations can duplicate the complete module in separate codegen units.
static WASM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/lh.wasm"));
/// What `/lh.wasm` says when this build carries no client.
const WASM_ABSENT: &str = "this build of lh serves no WebAssembly client: rebuild with LH_WASM set to a lh-wasm artifact\n";

fn ui_commands(cfg: &Config) -> std::collections::BTreeMap<String, String> {
    let rows = cfg.ui.commands.rows();
    rows.map(|(alias, name, _)| (alias.to_owned(), name.to_owned()))
        .collect()
}
/// What one `/` command does here, and whether the client must read the session again.
type Run = fn(&mut View, Option<String>) -> Result<bool>;
/// Every `/` command and what the web client does with it. The grammar is
/// `command::HELP`, this table is the other half, and a test holds the two together.
/// `prompt` serves new, session, rewind and compact before here.
const COMMANDS: &[(&str, Run)] = &[
    ("new", unsupported),
    ("name", name),
    // The browser cannot select a profile; choose it when starting the server.
    ("profile", unsupported),
    ("effort", effort),
    ("shell", shell),
    ("session", unsupported),
    ("rewind", unsupported),
    // `/archive` hides a session and `/delete` removes it; the terminal UI owns
    // both. A page is bound to its session's id, and hiding or deleting it under
    // the other pages of a shared session is not one viewer's call.
    ("archive", unsupported),
    ("delete", unsupported),
    ("compact", unsupported),
    ("cache", cache),
    // The transcript pager belongs to the portable view's retained document.
    ("transcript", unsupported),
    ("help", help),
    // `/q` quits the terminal UI. The server stops with Ctrl-C in its terminal.
    ("q", unsupported),
];

/// At most eight HTTP session adapters, below the runtime's 32 sessions and 64
/// clients. A fresh, uncreated session reservation occupies the same slots.
const VIEW_LIMIT: usize = 8;
type SharedView = Arc<Mutex<View>>;
/// An HTTP or cache lookup pin. Its release is published only AFTER the Arc drops,
/// so maintenance cannot miss the transition to an unpinned cached adapter.
#[derive(Clone)]
struct ViewLease {
    view: Option<SharedView>,
    wake: Option<Arc<Wake>>,
}
impl std::ops::Deref for ViewLease {
    type Target = SharedView;
    fn deref(&self) -> &SharedView {
        self.view.as_ref().expect("held view lease")
    }
}
impl Drop for ViewLease {
    fn drop(&mut self) {
        drop(self.view.take());
        if let Some(wake) = &self.wake {
            wake.poke();
        }
    }
}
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
    /// Returns the evicted adapter so its connection closes after the map unlocks.
    /// Requests and event streams pin their Arc until they end.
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

/// A prepared loopback endpoint, acquired before explicit session settings are
/// applied, as `Private::bind` is. Either standard loopback address selects the
/// port, and both families are held before minting an unpredictable origin. The owned
/// private startup link is removed on drop.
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
        // Origin and Bearer entropy are independent, and both are minted only after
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

/// A checked and acquired private ingress backend. Construct it before explicit
/// session changes are applied, so invalid ingress has no log effects.
pub struct Private {
    backend: lh_host::socket::PrivateSocket,
    access: Access,
}
impl Private {
    pub fn bind(path: &Path, origin: &str) -> Result<Self> {
        let access = Access::proxy(origin)?;
        Ok(Self {
            backend: socket::bind(path)?,
            access,
        })
    }
}

/// A persistent listener, not a persistent session execution owner. Selection belongs
/// to /s/ID/ pages, and the bounded map contains only transport adapters.
pub struct Serve {
    cfg: Config,
    config_path: PathBuf,
    sessions: PathBuf,
    initial: String,
    initial_path: PathBuf,
    clock: Clock,
    views: Mutex<Views>,
    maintenance: Arc<Wake>,
    stopped: AtomicBool,
    start: lh_host::client::Start,
}
impl Serve {
    pub fn new(
        cfg: Config,
        config_path: &Path,
        sessions: &Path,
        selected: Option<&Path>,
        name: Option<String>,
        clock: Clock,
        start: lh_host::client::Start,
    ) -> Result<Self> {
        let maintenance = Wake::new()?;
        let mut view = View::new(
            cfg.clone(),
            config_path,
            sessions,
            selected,
            name,
            clock.clone(),
            start,
        )?;
        view.maintenance = Some(maintenance.clone());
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
            start,
            views: Mutex::new(views),
            maintenance,
            stopped: AtomicBool::new(false),
        })
    }
    fn lease(&self, view: SharedView) -> ViewLease {
        ViewLease {
            view: Some(view),
            wake: Some(self.maintenance.clone()),
        }
    }
    fn view(&self, id: &str) -> Result<ViewLease> {
        if self.stopped.load(Ordering::Acquire) {
            return Err(Error::new(Error::RUNTIME_DISCONNECTED));
        }
        if !web_id(id) {
            return Err(Error::new("InvalidArgument"));
        }
        if let Some(view) = lock(&self.views).get(id) {
            return Ok(self.lease(view));
        }
        // Resolution and loading happen outside the map lock. The startup reservation
        // has a stable ID even if it is evicted before its first authenticated use, and
        // no request invents another nonexistent session.
        let path = if id == self.initial {
            self.initial_path.clone()
        } else {
            session::id::find(&self.sessions, id).ok_or(Error::new(Error::UNKNOWN_SESSION))?
        };
        if session::id::id(&self.sessions, &path) != id {
            return Err(Error::new(Error::UNKNOWN_SESSION));
        }
        let (mut cfg, inspection) = match view::resume(
            &self.config_path,
            &path,
            &self.sessions,
            None,
            true,
            self.clock.clone(),
            self.start,
        )? {
            Some((cfg, inspection)) => (cfg, Some(inspection)),
            None if id == self.initial && !path.exists() => (self.cfg.clone(), None),
            None => return Err(Error::new(Error::UNKNOWN_SESSION)),
        };
        if cfg.name != self.cfg.name {
            return Err(Error::new("SessionProfileMismatch"));
        }
        cfg.auto = self.cfg.auto;
        let mut view = View::new(
            cfg,
            &self.config_path,
            &self.sessions,
            Some(&path),
            None,
            self.clock.clone(),
            self.start,
        )?;
        view.maintenance = Some(self.maintenance.clone());
        let view = Arc::new(Mutex::new(view));
        drop(inspection);
        let (selected, evicted) = {
            let mut views = lock(&self.views);
            if self.stopped.load(Ordering::Acquire) {
                return Err(Error::new(Error::RUNTIME_DISCONNECTED));
            }
            if let Some(existing) = views.get(id) {
                return Ok(self.lease(existing));
            }
            let evicted = views.insert(id.into(), view.clone())?;
            (view, evicted)
        };
        drop(evicted);
        self.maintenance.poke();
        Ok(self.lease(selected))
    }
    /// A new session's page, named `name`, starting with the shell `from`,
    /// else with what the profile's `shell` prints.
    fn reserve(&self, name: Option<String>, from: Option<Argv>) -> Result<String> {
        let mut cfg = self.cfg.clone();
        cfg.shell = from;
        if self.stopped.load(Ordering::Acquire) {
            return Err(Error::new(Error::RUNTIME_DISCONNECTED));
        }
        if name
            .as_deref()
            .is_some_and(|name| !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidName"));
        }
        loop {
            let mut view = View::new(
                cfg.clone(),
                &self.config_path,
                &self.sessions,
                None,
                name.clone(),
                self.clock.clone(),
                self.start,
            )?;
            view.maintenance = Some(self.maintenance.clone());
            let id = view.id();
            let view = Arc::new(Mutex::new(view));
            let evicted = {
                let mut views = lock(&self.views);
                if self.stopped.load(Ordering::Acquire) {
                    return Err(Error::new(Error::RUNTIME_DISCONNECTED));
                }
                // session::fresh checks disk, not other uncreated reservations.
                if views.entries.contains_key(&id) {
                    continue;
                }
                views.insert(id.clone(), view)?
            };
            drop(evicted);
            self.maintenance.poke();
            return Ok(id);
        }
    }
    /// Where `/new` or `/session` goes; `/new` starts with the shell `from`.
    fn navigation(&self, command: Command, from: Option<Argv>) -> Result<String> {
        match command.name {
            "new" => self.reserve(command.arg, from),
            "session" => {
                let id = command.arg.ok_or(Error::new("InvalidArgument"))?;
                let view = self.view(&id)?;
                let id = lock(&view).id();
                Ok(id)
            }
            _ => Err(Error::new("UnknownCommand")),
        }
    }
    fn landing(&self) -> Result<String> {
        match self.view(&self.initial) {
            Ok(_) => Ok(page(&self.initial)),
            Err(error) if error.name() == Error::UNKNOWN_SESSION => {
                Ok(page(&self.reserve(None, None)?))
            }
            Err(error) => Err(error),
        }
    }
    fn tick(&self) -> Option<std::time::Duration> {
        let mut due: Option<std::time::Instant> = None;
        let ids: Vec<_> = lock(&self.views).entries.keys().cloned().collect();
        for id in ids {
            // Pin only the adapter being maintained, never the entire cache.
            let view = lock(&self.views)
                .entries
                .get(&id)
                .map(|(view, _)| view.clone());
            let Some(view) = view else {
                continue;
            };
            // A request or stream lease notifies again after it releases this lock and
            // its pin, so a skipped adapter needs no retry timer.
            let Ok(mut state) = view.try_lock() else {
                continue;
            };
            if let Some(next) = state.expire_recipients() {
                due = Some(due.map_or(next, |due| due.min(next)));
            }
            // This seeds once and then uses the same Watch for busy views with or
            // without a stream. The worker holds only a Weak while it waits.
            state.watched(&view);
            if state.streams == 0 && !state.busy && Arc::strong_count(&view) == 2 {
                // Only the map and this tick hold the view: neither a browser stream or
                // request nor accepted work needs an attachment. The listener stays up,
                // and a later request opens or autostarts the authority lazily.
                state.detach();
            }
        }
        due.map(|due| due.saturating_duration_since(self.clock.now()))
    }
    /// Ends only transport ownership, never accepted session execution. It wakes the
    /// streams too, because a local stop Flag need not be the process-global flag.
    fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        let views: Vec<_> = lock(&self.views)
            .entries
            .values()
            .map(|(view, _)| view.clone())
            .collect();
        for view in views {
            let mut state = lock(&view);
            state.closed = true;
            state.recipients.clear();
            state.detach();
            state.changed.bump();
        }
    }
    /// Consumes the endpoint acquired before any session-setting mutation, and prints
    /// only the private link's pathname, never its secret or URL.
    pub fn run(self, local: Local) -> Result<()> {
        let _signals = cancel::Signals::install()?;
        local.announce(&mut std::io::stderr())?;
        self.listen(local, &cancel::CANCELLED)
    }
    /// A private same-user backend for a same-host authenticated TLS proxy. The CLI
    /// must require --socket and --origin together, excluding --bind and port, and the
    /// proxy must forward Host and Origin unchanged.
    pub fn run_socket(self, private: Private) -> Result<()> {
        let Private { backend, access } = private;
        let listener = http::Listener::Unix(backend.listener.try_clone()?);
        let _signals = cancel::Signals::install()?;
        writeln!(std::io::stderr(), "lh: private HTTP backend")?;
        self.listen_backend(listener, access, &cancel::CANCELLED)
    }
    fn listen(self, local: Local, stop: &cancel::Flag) -> Result<()> {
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
        stop: &cancel::Flag,
    ) -> Result<()> {
        let server = Arc::new(self);
        let answering = server.clone();
        let access = Arc::new(access);
        let checking = access.clone();
        let gate: Arc<http::Gate> = Arc::new(move |request| authorize(&checking, request));
        let handle: Arc<http::Handler> = Arc::new(move |request, stream| {
            let _ = route(&answering, &access, request, stream);
        });
        struct Shutdown<'a>(&'a Serve);
        impl Drop for Shutdown<'_> {
            fn drop(&mut self) {
                self.0.shutdown();
            }
        }
        let _shutdown = Shutdown(&server);
        http::listen(listener, stop, handle, gate, &server.maintenance, &|| {
            server.tick()
        })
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
    session::id::valid_id(id)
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
/// This decodes and normalizes nothing: IDs are plain path components, including
/// PARENT/CHILD IDs. A page path ends in /, and an action splits from the right.
fn selected(path: &str) -> Result<(&str, &str)> {
    let rest = path.strip_prefix("/s/").ok_or(Error::new("NotFound"))?;
    let last = rest.rsplit_once('/').ok_or(Error::new("NotFound"))?;
    let (id, action) = if let Some(id) = rest.strip_suffix('/') {
        (id, "")
    } else if matches!(last.1, "sessions" | "prompt" | "answer" | "cancel") {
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

/// A receiving capability survives a disconnected stream briefly, for an ACK or a reconnect.
const RECIPIENT_GRACE: std::time::Duration = std::time::Duration::from_secs(300);
struct Recipient {
    client: Client,
    touched: std::time::Instant,
    /// Only streams naming this capability pin it; other tabs cannot renew it.
    streams: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplicationAck {
    incarnation: String,
    recipient: String,
    generation: u64,
}

/// Everything the routes share. One lock covers it, because a turn runs one at a time
/// and what it leaves behind is small.
struct View {
    cfg: Config,
    config_path: PathBuf,
    sessions: PathBuf,
    path: PathBuf,
    name: Option<String>,
    /// The settings this server last read or wrote, so it writes only what
    /// changed; another view's changes in the log stay.
    settled: Option<Settings>,
    /// The shell the session's commands run through, once `/shell` here or
    /// in another view changed it from the header's.
    launcher: Option<Argv>,
    /// Log bytes this server is current with: a turn never answers what the
    /// user did not see. Another view's records advance it only as a client
    /// reads them; a write of this server's own, as it makes it.
    seen: Option<u64>,
    /// Metadata from the resident owner; never a second History or log fold.
    owner_facts: Option<lh_core::projection::Facts>,
    /// The log could not be read. Retried on owner changes or a new request.
    lost: bool,
    /// Attached lazily and released when idle without pinned HTTP requests
    /// or streams. Detaching never owns/stops accepted execution.
    client: Option<Client>,
    /// The approvals the authority holds, whole: every client reads them
    /// from here, so one that joined late knows what waits.
    pending: BTreeMap<(u64, u64), Question>,
    /// Memory-only warnings, bounded because they may echo provider text.
    /// Preserve upstream authority IDs across adapter recreation; Client owns
    /// consumption/deduplication, serialized with retention under this View.
    /// Native replay is bounded to 256 warnings, not guaranteed after overflow.
    warnings: Vec<(u64, String)>,
    /// What one of this server's own `/` commands said, for the clients that
    /// read after it. A note is transient, so it is bounded and numbered.
    notes: Vec<(u64, String)>,
    said: u64,
    /// The streams a browser holds open on this view. An input whose origin
    /// is gone is only claimed while one is reading.
    streams: usize,
    /// Runtime-owned until the client that received the frame acknowledges
    /// it; then the authority may forget the text.
    returned: BTreeMap<u64, Returned>,
    recipients: BTreeMap<String, Recipient>,
    /// Inputs the authority accepted and has not started: what `/view` reads
    /// as a status, so a page shows what waits without polling.
    queued: Vec<Receipt>,
    run: Option<u64>,
    busy: bool,
    warming: lh_core::warming::Status,
    /// The session's log is faulted until a run reopens it.
    log_failed: bool,
    /// The run that ended last and what it reported, when the log holds no
    /// `Done` for it: a refusal or an unwind before the turn began.
    failure: Option<Failure>,
    /// The run whose failure this server already reported to its own stderr.
    failed: Option<u64>,
    /// The authority's last answer, which each client's follower reads by.
    status: Option<lh_host::client::Status>,
    /// One owner watch for streaming or busy cached views; never a cache pin.
    watch: Option<Arc<Client>>,
    /// Lifecycle notifications, absent only for standalone View fixtures.
    maintenance: Option<Arc<Wake>>,
    closed: bool,
    /// Bumped whenever this view changed: the streams wait on it.
    changed: Arc<Changed>,
    /// Admissions this view made: a watch answer that began before the
    /// latest one is older than what the view holds, and is not applied.
    admissions: u64,
    clock: Clock,
    start: lh_host::client::Start,
}
impl View {
    /// The session at `session`, or a new one under `sessions`. `name` names it, else it
    /// keeps the one it was given. One with no log starts with `cfg`'s shell, else with
    /// what the profile's `shell` prints.
    fn new(
        cfg: Config,
        config_path: &Path,
        sessions: &Path,
        session: Option<&Path>,
        name: Option<String>,
        clock: Clock,
        start: lh_host::client::Start,
    ) -> Result<Self> {
        let mut server = Self {
            cfg,
            config_path: config_path.to_owned(),
            sessions: sessions.to_owned(),
            path: PathBuf::new(),
            name,
            settled: None,
            launcher: None,
            // A session with no log is followed from zero, as the terminal UI follows one
            // it just made, so the guard stays on.
            seen: Some(0),
            owner_facts: None,
            lost: false,
            client: None,
            pending: BTreeMap::new(),
            warnings: Vec::new(),
            notes: Vec::new(),
            said: 0,
            streams: 0,
            returned: BTreeMap::new(),
            recipients: BTreeMap::new(),
            queued: Vec::new(),
            run: None,
            busy: false,
            warming: lh_core::warming::Status::default(),
            log_failed: false,
            failure: None,
            failed: None,
            status: None,
            watch: None,
            maintenance: None,
            closed: false,
            changed: Arc::default(),
            admissions: 0,
            clock,
            start,
        };
        server.path = match session {
            Some(path) => path.to_owned(),
            None => session::fresh(sessions)?,
        };
        view::start(&mut server.cfg, &server.path, &server.clock)?;
        if server.path.exists() {
            let view::Prepared { client, facts, .. } = view::open(
                &server.cfg,
                &server.path,
                &server.sessions,
                server.name.as_deref(),
                server.clock.clone(),
                start,
            )?;
            server.name = server
                .name
                .take()
                .or_else(|| facts.settings.as_ref()?.name.clone());
            server.launcher = facts.settings.as_ref().and_then(|s| s.shell.clone());
            server.settled = facts.settings.clone();
            server.seen = Some(facts.end);
            server.owner_facts = Some(facts);
            server.client = Some(client);
        }
        Ok(server)
    }
    /// Retires only disconnected capabilities, without acknowledging their offers.
    /// Native detach re-orphans their input after any in-flight ACK clone ends.
    fn expire_recipients(&mut self) -> Option<std::time::Instant> {
        let now = self.clock.now();
        let mut due: Option<std::time::Instant> = None;
        self.recipients.retain(|_, recipient| {
            if recipient.streams != 0 {
                return true;
            }
            let end = recipient.touched + RECIPIENT_GRACE;
            if end <= now {
                return false;
            }
            due = Some(due.map_or(end, |due| due.min(end)));
            true
        });
        due
    }
    fn detach(&mut self) {
        // The client drops without an ACK, so the runtime re-orphans anything not delivered.
        self.client = None;
        self.status = None;
        self.unwatch();
        // A new client replays the native latest 256 warnings, even when it reattaches
        // to the same runtime, and a retired cache's warnings are never relabelled with a
        // replacement authority's incarnation.
        self.warnings.clear();
        self.returned.clear();
        self.queued.clear();
    }
    fn connected(&mut self) -> Result<()> {
        if self.closed {
            return Err(Error::new(Error::RUNTIME_DISCONNECTED));
        }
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
            self.name.as_deref(),
            self.clock.clone(),
            self.start,
        )?;
        self.client = Some(client);
        self.pending.clear();
        self.run = None;
        self.busy = false;
        self.applied();
        self.save_settings()?;
        if let Some(wake) = &self.maintenance {
            wake.poke();
        }
        Ok(())
    }
    fn id(&self) -> String {
        session::id::id(&self.sessions, &self.path)
    }
    /// Says what a command did, where a client that reads after it sees it. A note is
    /// not durable, so it is bounded, and every client holds its own place in the ones
    /// this server has said.
    fn note(&mut self, content: &str) {
        self.said += 1;
        self.notes.push((self.said, content.into()));
        while self.notes.len() > NOTE_COUNT {
            self.notes.remove(0);
        }
    }
    /// Refuses what only a free session can do, because one turn runs at a time.
    fn idle(&self) -> Result<()> {
        match self.busy {
            true => Err(Error::new("Busy")),
            false => Ok(()),
        }
    }
    /// This server wrote `range` of the log, so it has seen it and following goes on from
    /// there.
    fn wrote(&mut self, range: std::ops::Range<u64>) {
        self.seen = Some(range.end);
        // The runtime did not make this change, so every view of the session is told.
        if let Some(client) = &self.client {
            let _ = client.wake();
        }
    }
    /// Refreshes metadata from the sole owner, without a physical suffix scan.
    fn follow(&mut self) {
        let Some(client) = &self.client else {
            return;
        };
        match client.facts().settled() {
            Ok(facts) => {
                self.lost = false;
                let settings = facts.settings.clone();
                self.owner_facts = Some(facts);
                if !self.busy
                    && let Some(settings) = settings
                {
                    self.adopt_settings(settings);
                }
            }
            Err(_) if !self.lost => {
                self.lost = true;
                self.note("the log can no longer be followed");
            }
            Err(_) => {}
        }
    }
    fn reread(&mut self) {
        self.follow();
    }
    /// The settings this server records: its name, profile, effort, and the shell the
    /// session runs through.
    fn settings(&self) -> Settings {
        view::settings(&self.cfg, self.name.clone(), self.launcher.clone())
    }
    fn adopt_settings(&mut self, settings: Settings) {
        let notes = view::follow(
            &mut self.cfg,
            &self.config_path,
            &mut self.name,
            &mut self.launcher,
            &mut self.settled,
            settings,
        );
        for note in notes {
            self.note(&note);
        }
    }
    fn owner(&self) -> Result<&Client> {
        self.client.as_ref().ok_or(Error::new("RuntimeUnavailable"))
    }
    fn client(&mut self) -> Result<Client> {
        self.connected()?;
        self.owner().cloned()
    }
    /// Admits `task` as the caller observed the session in `target`. A prompt waits
    /// for a running turn's next pause, as one typed in the terminal UI does, and
    /// `exact` also holds the caller to the run it observed.
    fn admit(
        &mut self,
        task: Task,
        target: &Observed,
        exact: bool,
    ) -> Result<lh_host::client::Admission> {
        self.connected()?;
        self.applied();
        self.follow();
        // This View's mutex excludes every other poll of its Client, so the caller's
        // observation is checked after polling and the admission follows without another
        // poll. Non-queuing owner admission atomically rejects a racing run.
        match exact {
            true => self.check_target(target)?,
            false => self.owner()?.target(&target.incarnation)?,
        }
        let client = self
            .client
            .as_mut()
            .ok_or(Error::new("RuntimeUnavailable"))?;
        client.configure(&self.cfg)?;
        let receipt = client.admit(Admit {
            task,
            seen: Some(target.seen),
            expected: target.run,
            scripted: false,
            name: None,
        })?;
        self.admitted(&receipt);
        Ok(receipt)
    }
    fn check_target(&self, target: &Observed) -> Result<()> {
        let client = self.owner()?;
        client.target(&target.incarnation)?;
        if client.current_run() != target.run {
            return Err(Error::new("RuntimeChanged"));
        }
        Ok(())
    }
    /// An admission was accepted, so what the authority holds now, which every
    /// client's follower reads by, replaces what it held before. A run that already
    /// ended stays this view's target until the watch, which asks again at once, says
    /// so.
    fn admitted(&mut self, receipt: &lh_host::client::Admission) {
        self.admissions += 1;
        self.applied();
        if self.run.is_none() {
            self.run = Some(receipt.run);
            self.busy = true;
        }
    }
    /// Asks the common authority without retaining an execution owner. Its callbacks
    /// never wait on HTTP clients, and SSE keeps this view's replay.
    fn applied(&mut self) {
        let Some(client) = self.client.as_ref() else {
            return;
        };
        let status = client.status(self.streams > 0);
        self.apply(status);
    }
    /// A Client observation has consumed these memory-only events, so they drain
    /// into the bounded store before obsolete facts are rejected, and status
    /// application cannot publish the same reply twice. Background watch consumption
    /// waits until this View is locked, so a foreground status sees retained older
    /// warnings first.
    fn retain_warnings(&mut self, warnings: &mut Vec<(u64, String)>) -> bool {
        if warnings.is_empty() {
            return false;
        }
        self.warnings.append(warnings);
        if self.warnings.len() > WARNING_COUNT {
            drop(self.warnings.drain(..self.warnings.len() - WARNING_COUNT));
        }
        true
    }
    fn apply(&mut self, status: Result<lh_host::client::Status>) {
        let mut status = match status {
            Ok(status) => {
                self.status = Some(status.clone());
                status
            }
            Err(_) => {
                self.note("RuntimeDisconnected; accepted work may still be running");
                self.pending.clear();
                self.busy = false;
                self.run = None;
                // Transport loss is not an observed idle authority, so the last actual
                // target stays until a successful attach.
                self.detach();
                return;
            }
        };
        self.retain_warnings(&mut status.warnings);
        // The whole pending set goes every time: a client that joined late reads what
        // waits, and one that answered elsewhere reads the removal.
        let (_, _) = Question::replace(&mut self.pending, status.questions);
        // The whole waiting set goes every time, as the pending questions do, because a
        // status is what the authority holds at this moment, not a delta.
        self.queued = status.queued;
        for returned in status.returned {
            self.returned.insert(returned.sequence, returned);
        }
        self.warming = status.warming;
        self.log_failed = status.log_failed;
        self.run = status.busy;
        self.busy = self.run.is_some();
        self.failure = status.failure;
        if let Some(failure) = &self.failure
            && self.failed != Some(failure.run)
        {
            // This is the one thing no file of the session may hold: the words a refusal
            // or an unwind carried.
            self.failed = Some(failure.run);
            match &failure.error {
                Some(error) => {
                    let _ = writeln!(
                        std::io::stderr(),
                        "lh: turn failed: {}",
                        lh_core::text::escape(error, &[])
                    );
                }
                None => {
                    let _ = writeln!(std::io::stderr(), "lh: turn failed");
                }
            }
        }
        if !self.busy
            && let Err(error) = self.save_settings()
        {
            self.note(&format!("{} not recorded", error.name()));
        }
    }
    /// Runs a `/` command, and answers true when the client must read the session again.
    fn command(&mut self, command: Command) -> Result<bool> {
        let (_, run) = COMMANDS
            .iter()
            .find(|(name, _)| *name == command.name)
            .ok_or(Error::new("UnknownCommand"))?;
        run(self, command.arg)
    }
    /// Records the settings the client changed, where they differ from the ones this
    /// server last read or wrote. A session that does not exist yet, or whose log holds
    /// nothing yet, keeps them for its first turn.
    fn save_settings(&mut self) -> Result<()> {
        let settings = self.settings();
        if !settings.differs(self.settled.as_ref()) {
            return Ok(());
        }
        if self.client.is_none() {
            if !self.path.join(session::LOG).exists() {
                return Ok(());
            }
            self.connected()?;
            return self.save_settings();
        }
        let written = view::synchronize(
            self.owner()?,
            &self.cfg,
            self.settled.as_ref(),
            &settings,
            self.seen,
            self.busy,
            Default::default(),
        )?;
        self.settled = Some(settings);
        if let Some(written) = written {
            self.wrote(written);
        }
        Ok(())
    }
    /// Sends from `cfg` from here on. Its effort goes through the authority, which
    /// records it and changes only the effort of the session's frame, at once or after
    /// accepted work.
    fn apply_effort(&mut self, mut cfg: Config) -> Result<()> {
        cfg.auto = self.cfg.auto;
        self.follow();
        let label = format!("effort {}", cfg.effort.unwrap_or(Effort::Default).label());
        if !self.busy && !self.path.exists() {
            self.cfg = cfg;
            self.note(&label);
            return Ok(());
        }
        self.connected()?;
        let settings = view::settings(&cfg, self.name.clone(), self.launcher.clone());
        let applied = view::effort(
            self.owner()?,
            &cfg,
            self.settled.as_ref(),
            &settings,
            self.seen,
            self.busy,
        )?;
        self.settled = Some(settings);
        self.cfg = cfg;
        if let Some(written) = applied.written {
            self.wrote(written);
        }
        if applied.deferred {
            self.note(&format!("{label}; applies after accepted work"));
        } else if let Some(change) = applied.change {
            self.note(&format!("{label}; {change}"));
        } else {
            self.note(&label);
        }
        Ok(())
    }
    /// Drops the last `count` prompts and returns the first to this requester. Only the
    /// count is broadcast, because the body belongs to the HTTP completion.
    fn rewind(&mut self, count: usize) -> Result<String> {
        self.connected()?;
        let seen = self.seen.ok_or(Error::new("SessionChanged"))?;
        let (written, prompt) = self.owner()?.rewind(seen, count)?;
        self.wrote(written);
        self.note(&format!("dropped {}", prompts(count)));
        Ok(prompt)
    }
}
/// `/cache`: the same status, economics and accounting the terminal shows.
/// The totals are the view's own fold of the whole log, kept current.
fn cache(serve: &mut View, _: Option<String>) -> Result<bool> {
    serve.connected()?;
    serve.follow();
    let facts = serve
        .owner_facts
        .as_ref()
        .ok_or(Error::new("RuntimeUnavailable"))?;
    serve.note(&lh_front::state::cache_diagnostic(
        &serve.warming,
        &facts.warming,
        facts.warm_requests,
        serve.clock.wall_ms(),
    ));
    Ok(false)
}

/// `/help`: the grammar, as the terminal UI shows it.
fn help(serve: &mut View, _: Option<String>) -> Result<bool> {
    serve.note(command::HELP);
    Ok(false)
}
/// A command only the terminal UI, or the server's own start, serves.
fn unsupported(_: &mut View, _: Option<String>) -> Result<bool> {
    Err(Error::new("UnsupportedCommand"))
}
/// `/name [TEXT]`: name this session, or clear the name.
fn name(serve: &mut View, name: Option<String>) -> Result<bool> {
    if name
        .as_deref()
        .is_some_and(|name| !lh_core::text::valid_label(name))
    {
        return Err(Error::new("InvalidName"));
    }
    let note = match name.as_deref() {
        Some(name) => format!("name {name}"),
        None => "name cleared".into(),
    };
    let previous = std::mem::replace(&mut serve.name, name);
    if let Err(error) = serve.save_settings() {
        serve.name = previous;
        return Err(error);
    }
    if !serve.busy && !serve.path.exists() {
        serve.detach();
    }
    serve.note(&note);
    Ok(true)
}
/// `/shell TEXT`: the shell this session's commands run through from now
/// on, one word per line. `prompt` answers `/shell` alone.
fn shell(serve: &mut View, text: Option<String>) -> Result<bool> {
    let next = Argv::read(&text.ok_or(Error::new("InvalidArgument"))?)?;
    let note = format!("shell {}", next.line());
    if !serve.busy && !serve.path.join(session::LOG).exists() {
        // No header yet: the first turn writes this one.
        serve.cfg.shell = Some(next);
    } else {
        let previous = serve.launcher.replace(next);
        if let Err(error) = serve.save_settings() {
            serve.launcher = previous;
            return Err(error);
        }
    }
    serve.note(&note);
    Ok(true)
}
/// `/effort [VALUE]`: set the reasoning effort.
fn effort(serve: &mut View, value: Option<String>) -> Result<bool> {
    let value = value.ok_or(Error::new("InvalidArgument"))?;
    let mut next = serve.cfg.clone();
    let effort =
        Effort::parse(&value).ok_or_else(|| lh_config::settings::invalid_effort(next.efforts()))?;
    next.set_effort(effort)?;
    serve.apply_effort(next)?;
    Ok(true)
}
/// `/rewind [N]`: drop the last N prompts.
fn rewind(serve: &mut View, count: Option<String>) -> Result<String> {
    serve.idle()?;
    let count = match count {
        Some(count) => count.parse().map_err(|_| Error::new("InvalidArgument"))?,
        None => 1,
    };
    serve.rewind(count)
}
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
        let url = lh_core::url::Url::parse(origin).map_err(|_| Error::new("InvalidOrigin"))?;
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

/// Only static shells and the bundle their pages load are public. A
/// header-bearing root request is the authenticated bootstrap, not a second
/// login endpoint. No view lookup, body decoding, or cache admission precedes
/// this default-protected gate.
fn public_page(request: &http::Request) -> bool {
    request.method == "GET"
        && (request.path() == "/"
            || is_asset(request.path())
            || selected(request.path())
                .is_ok_and(|(_, action)| action.is_empty() || action == APP_PAGE))
}

/// One build-addressed bundle: relative module imports retain this prefix.
fn bundle_version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        let mut bytes = Vec::new();
        for asset in [
            APP_JS.as_bytes(),
            DOCUMENT_JS.as_bytes(),
            COMPOSER_JS.as_bytes(),
            BOOT_JS.as_bytes(),
            TRANSPORT_JS.as_bytes(),
            LH_JS.as_bytes(),
            JSON_JS.as_bytes(),
            LH_CSS.as_bytes(),
            WASM,
        ] {
            bytes.extend_from_slice(&(asset.len() as u64).to_le_bytes());
            bytes.extend_from_slice(asset);
        }
        lh_core::digest::hex(&file::sha256(&bytes))
    })
}
fn asset_name(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/assets/")?;
    let (version, name) = rest.split_once('/')?;
    (version == bundle_version() && !name.contains('/')).then_some(name)
}
fn is_asset(path: &str) -> bool {
    asset_name(path).and_then(asset_bytes).is_some()
}
fn wasm_asset() -> Option<&'static [u8]> {
    (!WASM.is_empty()).then_some(WASM)
}
fn asset_bytes(name: &str) -> Option<(&'static str, &'static [u8])> {
    let js = "text/javascript; charset=utf-8";
    Some(match name {
        "app.mjs" => (js, APP_JS.as_bytes()),
        "document.mjs" => (js, DOCUMENT_JS.as_bytes()),
        "composer.mjs" => (js, COMPOSER_JS.as_bytes()),
        "boot.mjs" => (js, BOOT_JS.as_bytes()),
        "transport.mjs" => (js, TRANSPORT_JS.as_bytes()),
        "lh.mjs" => (js, LH_JS.as_bytes()),
        "json.mjs" => (js, JSON_JS.as_bytes()),
        "lh.css" => ("text/css; charset=utf-8", LH_CSS.as_bytes()),
        "lh.wasm" => ("application/wasm", WASM),
        _ => return None,
    })
}
fn asset_of(stream: &mut Stream, path: &str, cached: Option<&str>) -> Result<()> {
    let name = asset_name(path).ok_or(Error::new("NotFound"))?;
    let (kind, bytes) = asset_bytes(name).ok_or(Error::new("NotFound"))?;
    if name == "lh.wasm" && wasm_asset().is_none() {
        return http::missing_asset(stream, WASM_ABSENT);
    }
    http::asset(stream, kind, bytes, cached)
}
fn bundle_page(page: &str) -> String {
    page.replace("@ASSETS@", &format!("/assets/{}", bundle_version()))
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

/// Navigation omits Origin, but every supplied Origin is exact on every
/// route. Mutations require it. Fresh local hosts and configured proxy hosts
/// are never interchangeable; no alias or old-origin redirect is accepted.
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
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pick {
    name: String,
    argument: String,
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
    fn command(&self, aliases: &Aliases) -> Result<Option<Command>> {
        if !lh_core::text::valid(&self.text, PROMPT_LIMIT) {
            return Err(Error::new("InvalidPrompt"));
        }
        if let Some(target) = &self.target {
            target.validate()?;
        }
        let command = self
            .text
            .strip_prefix('/')
            .map(|line| command::parse(line, aliases))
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
        if !lh_core::text::valid(&self.incarnation, 128) || self.run == Some(0) {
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
        if !lh_core::text::valid(&self.incarnation, 128) || self.run == 0 {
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
    let mut started = false;
    let result = (|| -> Result<()> {
        authorize(access, &request)?;
        let (method, path) = (request.method.as_str(), request.path());
        match (method, path) {
            ("GET", "/") => {
                if matches!(access, Access::Local { .. })
                    && request.header("authorization").is_some()
                {
                    let landing = server.landing()?;
                    return http::json(&mut stream, 200, &json!({"navigate": landing}));
                }
                // The public shell is inert even after cache eviction. Its
                // known startup ID is resolved only by an authorized action.
                let page = BOOT.replace("@SESSION@", &server.initial);
                return http::app(&mut stream, &bundle_page(&page));
            }
            (_, "/") => return Err(Error::new("MethodNotAllowed")),
            ("GET", asset) if is_asset(asset) => {
                return asset_of(&mut stream, asset, request.header("if-none-match"));
            }
            (_, asset) if is_asset(asset) => return Err(Error::new("MethodNotAllowed")),
            _ => {}
        }
        let (id, action) = selected(path)?;
        if method == "GET" && (action == APP_PAGE || action.is_empty()) {
            // The page says how this origin authorizes it; the rest is static.
            let page = match access {
                Access::Local { .. } => APP.to_owned(),
                Access::Proxy { .. } => APP.replace(ACCESS_META_CAPABILITY, ACCESS_META_PROXY),
            };
            // The shell is the same bytes for every id: a session's own facts
            // arrive, authenticated, with the first state packet.
            let page = page
                .replace("@PROGRAM@", lh_host::NAME)
                .replace("@TITLE@", lh_host::TITLE)
                .replace("@VERSION@", lh_host::VERSION)
                .replace(
                    "@UNAVAILABLE@",
                    lh_front::projection::Labels::default().unavailable,
                );
            return http::app(&mut stream, &bundle_page(&page));
        }

        // Parse every mutation before cache admission/eviction or runtime
        // attachment. Missing or malformed exact targets have no effects.
        match (method, action) {
            ("POST", "receive") => {
                let requested: Option<String> = body(&request)?;
                let view = server.view(id)?;
                let mut view = lock(&view);
                let incarnation = view.client()?.incarnation;
                let now = view.clock.now();
                let _ = view.expire_recipients();
                view.recipients.retain(|_, recipient| {
                    recipient.streams != 0 || recipient.client.incarnation == incarnation
                });
                let token = if let Some(token) = requested.filter(|token| {
                    view.recipients
                        .get(token)
                        .is_some_and(|recipient| recipient.client.incarnation == incarnation)
                }) {
                    view.recipients
                        .get_mut(&token)
                        .expect("retained recipient")
                        .touched = now;
                    token
                } else {
                    if view.recipients.len() >= 16 {
                        return Err(Error::new("RuntimeCapacity"));
                    }
                    let client = Client::attach(&view.path, &view.sessions, view.clock.clone())?;
                    client.receive()?;
                    let token = file::random()?;
                    let touched = view.clock.now();
                    view.recipients.insert(
                        token.clone(),
                        Recipient {
                            client,
                            touched,
                            streams: 0,
                        },
                    );
                    token
                };
                drop(view);
                // Arm/rearm after publishing the capability, including the gap
                // before its first stream. The request lease also wakes on exit.
                server.maintenance.poke();
                http::json(&mut stream, 200, &json!({"recipient":token}))
            }
            ("POST", "ack") => {
                let ack: ApplicationAck = body(&request)?;
                if ack.generation == 0 || ack.recipient.len() != 43 {
                    return Err(Error::new("InvalidArgument"));
                }
                let view = server.view(id)?;
                let client = {
                    let view = lock(&view);
                    let recipient = view
                        .recipients
                        .get(&ack.recipient)
                        .ok_or(Error::new("RuntimeCursor"))?;
                    if recipient.client.incarnation != ack.incarnation {
                        return Err(Error::new("RuntimeIncarnation"));
                    }
                    recipient.client.clone()
                };
                client.acknowledge(ack.generation)?;
                http::json(&mut stream, 200, &json!({"ok":true}))
            }
            ("POST", "send-now") => {
                let target: Target = body(&request)?;
                target.validate()?;
                let view = server.view(id)?;
                let client = lock(&view).client()?;
                if client.incarnation != target.incarnation {
                    return Err(Error::new("RuntimeIncarnation"));
                }
                let accepted = client.send_now(target.run)?;
                woken(&view);
                http::json(&mut stream, 200, &json!({"ok":accepted}))
            }
            ("POST", "pick") => {
                let pick: Pick = body(&request)?;
                if !matches!(pick.name.as_str(), "effort" | "session" | "rewind")
                    || pick.argument.len() > lh_front::prompt::INPUT_LIMIT
                {
                    return Err(Error::new("UnsupportedCommand"));
                }
                let view = server.view(id)?;
                choices(&view, &pick.name, &mut stream)
            }
            ("GET", "ui") => http::json(
                &mut stream,
                200,
                &lh_front::env::UiSettings {
                    keys: Some(server.cfg.ui.keys.configured()),
                    commands: ui_commands(&server.cfg),
                },
            ),
            ("POST", "prompt") => {
                let asked: Asked = body(&request)?;
                let command = asked.command(&server.cfg.ui.commands)?;
                let view = server.view(id)?;
                let answered = prompt(server, &view, asked, command, &mut stream);
                woken(&view);
                answered
            }
            ("POST", "read") => {
                let query: lh_core::projection::Read = body(&request)?;
                // Never forward native/private capabilities through HTTP.
                if !matches!(
                    query,
                    lh_core::projection::Read::Head
                        | lh_core::projection::Read::Before { .. }
                        | lh_core::projection::Read::After { .. }
                        | lh_core::projection::Read::Live { .. }
                        | lh_core::projection::Read::Record { .. }
                ) {
                    return Err(Error::new("InvalidArgument"));
                }
                let view = server.view(id)?;
                let client = lock(&view).client()?;
                // A refusal is answered, not failed: 200 with the head that
                // supersedes the read, which a page reseeds from.
                let reply = match query {
                    lh_core::projection::Read::Head => {
                        lh_core::projection::Reply::Head(Box::new(client.seed().settled()?.head))
                    }
                    query => match client.read(query) {
                        lh_core::projection::Answer::Done(reply) => reply,
                        lh_core::projection::Answer::Stale(head) => {
                            lh_core::projection::Reply::Stale(head)
                        }
                        lh_core::projection::Answer::Fatal(error) => return Err(error),
                    },
                };
                http::json(&mut stream, 200, &reply)
            }
            ("POST", "link") => {
                let target: SourceLink = body(&request)?;
                let view = server.view(id)?;
                source_link(&view, target, &mut stream)
            }
            ("POST", "answer") => {
                let answer: Answer = body(&request)?;
                answer.validate()?;
                let view = server.view(id)?;
                let answered = answer_request(&view, answer, &mut stream);
                woken(&view);
                answered
            }
            ("POST", "cancel") => {
                let target: Target = body(&request)?;
                target.validate()?;
                let view = server.view(id)?;
                let answered = cancel(&view, target, &mut stream);
                woken(&view);
                answered
            }
            (_, "" | "app.html" | "view") if method != "GET" => Err(Error::new("MethodNotAllowed")),
            (_, "prompt" | "answer" | "cancel" | "link" | "read" | "pick") => {
                Err(Error::new("MethodNotAllowed"))
            }
            (_, "sessions" | "commands") => Err(Error::new("NotFound")),
            _ => {
                let view = server.view(id)?;
                match (method, action) {
                    ("GET", "view") => watch(&view, &request, &mut stream, &mut started),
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
        Err(error) if started => Err(error),
        Err(error) => http::json(
            &mut stream,
            error.class().http_status(),
            &json!({"error": error.name()}),
        ),
    }
}
/// `GET /view`: the events after `from`, then the ones that
/// come. The stream ends with the connection; a client that reconnects sends
/// the id of the last event it read.
/// Where one browser connection has read the session: the runtime that wrote
/// it, the log's length, and how many of the run's live lines it read.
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
fn frame(id: Option<&str>, event: &impl serde::Serialize) -> Result<Vec<u8>> {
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
struct Pinned(ViewLease, Option<String>);
impl Pinned {
    fn hold(serve: &Arc<Mutex<View>>, recipient: Option<&str>) -> Result<Self> {
        let mut view = lock(serve);
        let _ = view.expire_recipients();
        if let Some(token) = recipient {
            // Validate and pin atomically with expiry, not at a separate lookup.
            let recipient = view
                .recipients
                .get_mut(token)
                .ok_or(Error::new("RuntimeCursor"))?;
            recipient.streams += 1;
        }
        if view.streams == 0 {
            // A background wait captured claim=false. A first receiving
            // stream must seed claim=true now, not after the Watch deadline.
            view.unwatch();
        }
        view.streams += 1;
        let wake = view.maintenance.clone();
        drop(view);
        if let Some(wake) = &wake {
            wake.poke();
        }
        Ok(Self(
            ViewLease {
                view: Some(serve.clone()),
                wake,
            },
            recipient.map(str::to_owned),
        ))
    }
}
impl Drop for Pinned {
    fn drop(&mut self) {
        let mut view = lock(&self.0);
        let now = view.clock.now();
        if let Some(token) = &self.1
            && let Some(recipient) = view.recipients.get_mut(token)
        {
            recipient.streams -= 1;
            if recipient.streams == 0 {
                recipient.touched = now;
            }
        }
        view.streams = view.streams.saturating_sub(1);
        // Retire a possible claim=true wait. Maintenance restarts a busy
        // adapter's watch with claim=false after this stream releases its pin.
        if view.streams == 0 {
            view.unwatch();
        }
        // ViewLease wakes after this guard and its Arc have both been released.
    }
}
/// A view's version, bumped as it changes: its streams wait on it.
#[derive(Default)]
struct Changed {
    version: Mutex<u64>,
    signal: std::sync::Condvar,
}
impl Changed {
    fn version(&self) -> u64 {
        *lock(&self.version)
    }
    fn bump(&self) {
        *lock(&self.version) += 1;
        self.signal.notify_all();
    }
    /// Wakes every waiter without a change, so one whose stream ended stops.
    fn nudge(&self) {
        let _version = lock(&self.version);
        self.signal.notify_all();
    }
    /// Waits until the version passes `since`, `ended` is set, or `wait` passes, and
    /// answers true when it changed.
    fn wait(&self, since: u64, ended: &AtomicBool, wait: std::time::Duration) -> bool {
        let version = lock(&self.version);
        let (version, _) = self
            .signal
            .wait_timeout_while(version, wait, |version| {
                *version == since && !ended.load(Ordering::Acquire)
            })
            .unwrap_or_else(|e| e.into_inner());
        *version != since
    }
}
/// One browser connection's own reading of the session: its place in the log
/// and the run's live lines, and what it has already been told. Nothing is
/// shared, so two devices each continue from where each stopped.
struct Reading {
    cursor: Cursor,
    seed: Option<(lh_core::Head, u64, u64)>,
    /// The last read left a chunk unread: the next one does not wait.
    more: bool,
    /// Heads this connection has had replaced since it last read a part of
    /// one: `RESEEDS` of them in a row is a log edited faster than one head
    /// can be read, and the stream waits for it to stand still.
    refusals: u8,
    questions: BTreeMap<(u64, u64), Question>,
    questions_incarnation: String,
    /// Last upstream warning published to this stream.
    warned: u64,
    said: u64,
    returned: u64,
    control: Option<(String, Option<u64>)>,
    /// Whether this connection has been told what it is attached to. A session that has
    /// not begun keeps no log to read, so a fresh view is sent once, and not again at
    /// every look.
    started: bool,
    /// The last complete status sent, so idle policy changes are news too.
    status: Option<AuthorityEvent>,
    /// The session's facts as this connection was last told them: a change that no
    /// snapshot follows, a browser's `/effort` among them, is news.
    facts: Option<AuthorityEvent>,
    settings: Option<AuthorityEvent>,
    recipient: Option<String>,
}
impl Reading {
    fn new(cursor: Cursor) -> Self {
        Self {
            cursor,
            seed: None,
            more: false,
            refusals: 0,
            questions: BTreeMap::new(),
            questions_incarnation: String::new(),
            warned: 0,
            said: 0,
            returned: 0,
            control: None,

            started: false,
            status: None,
            facts: None,
            settings: None,
            recipient: None,
        }
    }
}
impl View {
    /// The shell the session's commands run through: the one recorded
    /// after the header, else the header's, else the one it starts with.
    fn shell(&self) -> Option<&Argv> {
        let facts = self.owner_facts.as_ref();
        let header = facts.and_then(|facts| facts.header.as_ref());
        view::launcher(&self.cfg, self.launcher.as_ref(), header.map(|h| &h.shell))
    }
    /// The session's facts as this server resolved them: what a page's banner and its
    /// colour tokens read. It follows the snapshot and says the same thing on every
    /// connection.
    fn facts(&self) -> AuthorityEvent {
        AuthorityEvent::Meta {
            facts: view::banner(
                &self.cfg,
                self.name.clone(),
                session::id::id(&self.sessions, &self.path),
                self.shell(),
                view::page_colors(&self.cfg),
            ),
            auto: self.cfg.auto,
        }
    }
    /// What one browser connection reads next, written in the authority's wire. A frame
    /// and a trace carry what no view may see.
    fn frames(&mut self, reading: &mut Reading) -> Result<Vec<Vec<u8>>> {
        let pieces = self.reading(reading)?;
        let status = self.status();
        let mut out = Vec::new();
        // The facts go out right after a snapshot, and between snapshots when they changed.
        let mut reset = false;
        for (resume, event) in &pieces {
            let id = resume.as_ref().map(Cursor::id);
            out.push(frame(id.as_deref(), event)?);
            if matches!(
                event,
                AuthorityEvent::Snapshot(_) | AuthorityEvent::Reset { .. }
            ) {
                out.push(frame(None, &self.facts())?);
                reset = true;
            }
        }
        let facts = self.facts();
        if reset {
            reading.facts = Some(facts);
        } else if reading.facts.is_some() && reading.facts.as_ref() != Some(&facts) {
            out.push(frame(None, &facts)?);
            reading.facts = Some(facts);
        }
        let settings = AuthorityEvent::UiSettings {
            keys: self.cfg.ui.keys.configured(),
            commands: ui_commands(&self.cfg),
        };
        if reading.settings.as_ref() != Some(&settings) {
            out.push(frame(None, &settings)?);
            reading.settings = Some(settings);
        }
        if let Some(token) = &reading.recipient
            && let Some(recipient) = self.recipients.get(token)
        {
            let status = recipient.client.status(true)?;
            if let Some(first) = status.returned.first() {
                out.push(frame(
                    None,
                    &AuthorityEvent::Delivery {
                        incarnation: recipient.client.incarnation.clone(),
                        recipient: token.clone(),
                        generation: first.sequence,
                        entries: status.returned,
                    },
                )?);
            }
        }
        if reading.seed.is_none() && (!out.is_empty() || reading.status.as_ref() != Some(&status)) {
            out.push(frame(None, &status)?);
            reading.status = Some(status);
        }
        Ok(out)
    }
    /// What the authority holds at this moment, as one status.
    fn status(&self) -> AuthorityEvent {
        AuthorityEvent::Status {
            status: self
                .status
                .as_ref()
                .and_then(|status| status.status.clone()),
            incarnation: self
                .client
                .as_ref()
                .map_or_else(String::new, |client| client.incarnation.clone()),
            end: self.status.as_ref().and_then(|status| status.seen),
            run: self.run,
            busy: self.busy,
            warming: self.warming.clone(),
            failure: self.failure.as_ref().map(Failed::of),
            warnings: (self.warnings.iter())
                .map(|(seq, text)| lh_core::authority::Notice {
                    seq: *seq,
                    level: lh_core::Level::Warning,
                    text: text.clone(),
                })
                .collect(),
            queued: self.queued.clone(),
            returned: self.returned.values().cloned().collect(),
            log_failed: self.log_failed,
        }
    }
    /// What one browser connection reads next: the session again from its bounded tail,
    /// or the records and live lines it has not read, and then the little that no file of
    /// the session holds. Each piece carries the cursor that resumes after it.
    fn reading(&mut self, reading: &mut Reading) -> Result<Vec<(Option<Cursor>, AuthorityEvent)>> {
        let Some(incarnation) = self
            .client
            .as_ref()
            .map(|client| client.incarnation.clone())
        else {
            return Ok(Vec::new());
        };
        // The authority and run this client may control come before the records that
        // belong to it, because an admission is not a thing the log holds.
        let now = (incarnation.clone(), self.run);
        let mut out = Vec::new();
        if reading.control.is_some() && reading.control.as_ref() != Some(&now) {
            out.push((
                Some(reading.cursor.clone()),
                AuthorityEvent::Control {
                    incarnation: incarnation.clone(),
                    run: self.run,
                    seen: reading.cursor.log,
                },
            ));
        }
        // A client that was told the session before it began reads it from its start, as
        // a fresh one reads what follows the head.
        if reading.cursor.incarnation.is_empty() || (reading.cursor.log == 0 && !reading.started) {
            out.extend(self.snapshot(reading, &incarnation, false)?);
        } else if reading.cursor.incarnation != incarnation {
            // The log survives a runtime replacement, but its live lines and upstream
            // warning sequences belong to that incarnation.
            reading.cursor.incarnation = incarnation.clone();
            reading.cursor.run = 0;
            reading.cursor.live = 0;
            reading.warned = 0;
        }
        // A client that joins mid-turn reads the session's tail and then the part of the
        // reply the turn has not recorded yet.
        if reading.seed.is_some() {
            out.extend(self.materialize(reading, &incarnation)?);
        }
        if reading.seed.is_none() {
            out.extend(self.advance(reading, &incarnation)?);
            reading.more |= reading.seed.is_some();
        }
        // No piece of an unfinished seed is a place to resume from.
        if reading.seed.is_some() {
            for piece in &mut out {
                piece.0 = None;
            }
            return Ok(out);
        }
        out.extend(self.notices(reading, &incarnation));
        // The exact authority and run this client may control, at the log length it has
        // read so far: never a permission grant. A settings change is no news for the
        // target, so it brings no frame of its own.
        let spoke = (out.iter()).any(|piece| {
            !matches!(
                piece.1,
                AuthorityEvent::Settings(_) | AuthorityEvent::Snapshot(_)
            )
        });
        if reading.control.as_ref() != Some(&now) || spoke {
            reading.control = Some(now);
            out.push((
                Some(reading.cursor.clone()),
                AuthorityEvent::Control {
                    incarnation,
                    run: self.run,
                    seen: reading.cursor.log,
                },
            ));
        }
        Ok(out)
    }
    fn notices(
        &self,
        reading: &mut Reading,
        incarnation: &str,
    ) -> Vec<(Option<Cursor>, AuthorityEvent)> {
        let mut out = Vec::new();
        // Question IDs restart with the authority, independently of the log cursor or a
        // document reset, so B's call is never deduplicated against A's, and A's vanished
        // question is never labelled as a resolution from B.
        if reading.questions_incarnation != incarnation {
            reading.questions.clear();
            reading.questions_incarnation = incarnation.to_owned();
        }
        // The approvals this client has not been told about come first, then the ones that
        // went away, because a browser shows a call and its resolution by id.
        let (resolved, added) = Question::replace(
            &mut reading.questions,
            self.pending.values().cloned().collect(),
        );
        for question in resolved {
            out.push((
                None,
                AuthorityEvent::Resolved {
                    incarnation: incarnation.to_owned(),
                    run: question.run,
                    id: question.id,
                },
            ));
        }
        for key in added {
            let question = self.pending[&key].clone();
            out.push((
                None,
                AuthorityEvent::Approval {
                    incarnation: incarnation.to_owned(),
                    run: question.run,
                    id: question.id,
                    tool_call_id: question.tool_call_id,
                    call: question.call,
                    why: question.why,
                    child: question.child,
                },
            ));
        }
        for (sequence, content) in &self.warnings {
            if *sequence > reading.warned {
                reading.warned = *sequence;
                out.push((
                    None,
                    AuthorityEvent::Notice(lh_core::authority::Notice {
                        seq: *sequence,
                        level: lh_core::Level::Warning,
                        text: content.clone(),
                    }),
                ));
            }
        }
        for (sequence, content) in &self.notes {
            if *sequence > reading.said {
                reading.said = *sequence;
                out.push((
                    None,
                    AuthorityEvent::Notice(lh_core::authority::Notice {
                        seq: *sequence,
                        level: lh_core::Level::Detail,
                        text: content.clone(),
                    }),
                ));
            }
        }
        for (sequence, returned) in &self.returned {
            if *sequence > reading.returned {
                reading.returned = *sequence;

                out.push((
                    None,
                    AuthorityEvent::Returned {
                        incarnation: incarnation.to_owned(),
                        sequence: *sequence,
                        text: returned.text.clone(),
                    },
                ));
            }
        }
        out
    }
    /// The next chunk of records and live lines this connection has not read, in the one
    /// order the runtime keeps. A log that no longer goes on from what it read sends it
    /// back to the snapshot head.
    fn advance(
        &mut self,
        reading: &mut Reading,
        incarnation: &str,
    ) -> Result<Vec<(Option<Cursor>, AuthorityEvent)>> {
        reading.more = false;
        // What this view shows never runs ahead of the status it acts on.
        let Some(through) = self.status.as_ref().map(|status| status.seen.unwrap_or(0)) else {
            return Ok(Vec::new());
        };
        let cursor = &reading.cursor;
        let cursor = lh_core::projection::Follow {
            log: cursor.log,
            run: cursor.run,
            live: cursor.live,
            only: false,
        };
        let followed = match self.owner()?.follow(cursor, through) {
            lh_core::projection::Answer::Done(followed) => followed,
            // The log was rewritten, or the fold moved under the cursor: the
            // head is folded again first.
            lh_core::projection::Answer::Stale(_) => {
                self.reread();
                if !self.reseeded(reading) {
                    return Ok(Vec::new());
                }
                reading.more = true;
                return self.snapshot(reading, incarnation, true);
            }
            lh_core::projection::Answer::Fatal(error) if error.name() == "SessionChanged" => {
                self.reread();
                if !self.reseeded(reading) {
                    return Ok(Vec::new());
                }
                reading.more = true;
                return self.snapshot(reading, incarnation, true);
            }
            lh_core::projection::Answer::Fatal(error) => return Err(error),
        };
        reading.more = followed.more;
        let mut out = Vec::new();
        for item in followed.items {
            let piece = match item {
                // Another view replaced the rows this connection shows. A
                // record event cannot carry that: an edit has no display
                // rank, so the page's fold drops it and the window stays on
                // rows whose next read names a head that is gone. The head
                // that supersedes them goes out instead, whole.
                lh_core::projection::Item::Record {
                    record: Record::Edit { .. },
                    ..
                } => {
                    self.reread();
                    if !self.reseeded(reading) {
                        return Ok(Vec::new());
                    }
                    reading.more = true;
                    return self.snapshot(reading, incarnation, true);
                }
                lh_core::projection::Item::Record { end, record } => {
                    reading.cursor.log = end;
                    self.seen = Some(self.seen.unwrap_or(0).max(end));
                    if let Record::Settings(settings) = &record {
                        self.took_settings(&mut out, settings.clone());
                    }
                    let Some(record) = Recorded::from_record(&record) else {
                        continue;
                    };
                    AuthorityEvent::Recorded { at: end, record }
                }
                lh_core::projection::Item::Live { at, position, live } => {
                    (reading.cursor.run, reading.cursor.live) = (position.run, position.end);
                    AuthorityEvent::Live {
                        at,
                        position,
                        live: redact(&live),
                    }
                }
            };
            out.push((Some(reading.cursor.clone()), piece));
        }
        // The step may also have passed lines it did not show.
        let next = followed.cursor;
        (reading.cursor.log, reading.cursor.run, reading.cursor.live) =
            (next.log, next.run, next.live);
        // A follow that reached the end without an edit to replace the window
        // is progress: the next refusal starts its own run.
        reading.refusals = 0;
        Ok(out)
    }
    /// Takes the settings another view recorded and tells the client reading now: the
    /// log holds the record, and this saves the client reading again for what the session
    /// calls itself.
    fn took_settings(
        &mut self,
        out: &mut Vec<(Option<Cursor>, AuthorityEvent)>,
        settings: Settings,
    ) {
        let changed = self.settled.as_ref() != Some(&settings);
        self.adopt_settings(settings.clone());
        if changed {
            out.push((
                None,
                AuthorityEvent::Settings(RecordedSettings::from(&settings)),
            ));
        }
    }
    /// Reads the session again from the bounded tail a fresh view keeps: for a client
    /// with no cursor, one this server did not write, and one whose log no longer goes on
    /// from what it had read. `reset` replaces what the client showed, so only a client
    /// that had a place is told to.
    fn snapshot(
        &mut self,
        reading: &mut Reading,
        incarnation: &str,
        reset: bool,
    ) -> Result<Vec<(Option<Cursor>, AuthorityEvent)>> {
        // The comparison happens before the cursor is replaced: a same-authority
        // snapshot keeps warning progress, and an explicit reset below keeps its existing
        // suppression rule, with the retained warnings sent in Status.
        if reading.cursor.incarnation != incarnation {
            reading.warned = 0;
        }
        reading.cursor = Cursor {
            incarnation: incarnation.into(),
            ..Cursor::default()
        };
        if reset {
            // What this connection was told is replaced with the session itself.
            reading.questions.clear();
            reading.control = None;

            reading.returned = 0;
            reading.said = self.said;
            reading.warned = self.warnings.last().map_or(0, |(sequence, _)| *sequence);
        }
        self.connected()?;
        let start = self.owner()?.seed().settled()?;
        if !self.busy
            && let Some(settings) = start.facts.settings.clone()
        {
            self.adopt_settings(settings);
        }
        self.owner_facts = Some(start.facts);
        let head = start.head;
        // There is no resumable cursor or control boundary until every continuation is
        // materialized, so a disconnect mid-seed starts from a fresh descriptor.
        reading.seed = Some((head, 0, 0));
        self.begins(reading, reset)
    }
    /// Tells a client what it is attached to: the first time, and whenever what it showed
    /// is replaced. A session with no log to read is looked at again and again, so only a
    /// client that has not been told is.
    fn begins(
        &mut self,
        reading: &mut Reading,
        reset: bool,
    ) -> Result<Vec<(Option<Cursor>, AuthorityEvent)>> {
        if reading.started && !reset {
            return Ok(Vec::new());
        }
        reading.started = true;
        let snapshot = self.bounded(reading)?;
        if let Some((head, index, _)) = &mut reading.seed {
            *index = head.first;
        }
        Ok(vec![
            (
                None,
                if reset {
                    AuthorityEvent::Reset { snapshot }
                } else {
                    AuthorityEvent::Snapshot(snapshot)
                },
            ),
            (
                None,
                AuthorityEvent::Settings(RecordedSettings::from(&self.settings())),
            ),
        ])
    }
    /// The bounded state a client starts from: the authority it is attached to, the run,
    /// the log boundary this server has read, whether a turn still runs, and where this
    /// connection's own reading stopped.
    fn bounded(&self, reading: &Reading) -> Result<Snapshot> {
        Ok(Snapshot {
            status: self
                .status
                .as_ref()
                .and_then(|status| status.status.clone()),
            incarnation: reading.cursor.incarnation.clone(),
            run: self.run,
            seen: reading.cursor.log,
            busy: self.busy,
            cursor: WireCursor {
                log: reading.cursor.log,
                live: reading.cursor.live,
            },
            head: reading
                .seed
                .as_ref()
                .ok_or(Error::new("ProjectionHead"))?
                .0
                .clone(),
        })
    }
    /// Whether this connection may have its head replaced again. `RESEEDS`
    /// heads in a row, with no part of any of them read, is a log edited
    /// faster than one head can be read: the connection keeps the window it
    /// shows and the seed it could not read, stops asking, and tries afresh
    /// on the next change. The step that hits the cap sends nothing more, so
    /// no step re-snapshots twice and no stream spins on a head already gone.
    fn reseeded(&mut self, reading: &mut Reading) -> bool {
        if reading.refusals >= RESEEDS {
            // The budget is whole again for the next change: the cap bounds
            // one run of refusals, not the connection's life.
            reading.refusals = 0;
            reading.more = false;
            return false;
        }
        reading.refusals += 1;
        true
    }
    /// At most 2 MiB of payload per service step: giant records carry exact
    /// continuations, never an oversized event or a hidden full-tail read.
    fn materialize(
        &mut self,
        reading: &mut Reading,
        incarnation: &str,
    ) -> Result<Vec<(Option<Cursor>, AuthorityEvent)>> {
        let mut out = Vec::new();
        let mut bytes = 0;
        while let Some((head, index, offset)) = &mut reading.seed {
            if *index == head.records {
                reading.cursor.log = head.end;
                self.seen = Some(self.seen.unwrap_or(0).max(head.end));
                // The head is the owner's newer word on the log's end than a status it
                // answered before.
                if let Some(status) = &mut self.status {
                    status.seen = status.seen.max(Some(head.end));
                }
                reading.seed = None;
                break;
            }
            if bytes >= 2 * 1024 * 1024 {
                break;
            }
            let client = self.owner()?;
            let part = match client.display_fragment(head.revision, *index, *offset) {
                lh_core::projection::Answer::Done(part) => {
                    reading.refusals = 0;
                    part
                }
                // Another view's edit replaced the rows this seed names: the
                // head that supersedes it starts the seed again.
                lh_core::projection::Answer::Stale(_) => {
                    if !self.reseeded(reading) {
                        return Ok(out);
                    }
                    reading.more = true;
                    return self.snapshot(reading, incarnation, true);
                }
                lh_core::projection::Answer::Fatal(error) => return Err(error),
            };
            bytes += part.bytes.len();
            match part.next {
                Some(next) => *offset = next,
                None => {
                    *index += 1;
                    *offset = 0;
                }
            }
            out.push((None, AuthorityEvent::Projection { fragment: part }));
        }
        reading.more = reading.seed.is_some();
        Ok(out)
    }
}
/// How long a stream waits with nothing to send before it says lh is there.
const PING: std::time::Duration = std::time::Duration::from_secs(25);
/// How many heads one connection may have replaced in a row before it waits
/// for the log to stand still.
const RESEEDS: u8 = 3;
/// Reads the session for one connection until it goes away. A client that reconnects
/// sends the id of the last event it read, and one that opens the stream afresh says
/// where from, or nowhere.
fn watch(
    serve: &Arc<Mutex<View>>,
    request: &http::Request,
    stream: &mut Stream,
    started: &mut bool,
) -> Result<()> {
    let mut reading = Reading::new(Cursor::parse(
        request
            .header("last-event-id")
            .or_else(|| request.query("from")),
    )?);
    // While the stream is open the view keeps its attachment, because the listener
    // detaches only views that nothing holds.
    reading.recipient = request.header("x-lh-view").map(str::to_owned);
    let pinned = Pinned::hold(serve, reading.recipient.as_deref())?;
    let changed = lock(serve).changed.clone();
    // A browser sends nothing more on its stream, so input there means it went away,
    // which ends this stream's wait and only its own.
    let ended = AtomicBool::new(false);
    let done = Wake::new()?;
    let fd = stream.as_raw_fd();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !ended.load(Ordering::Acquire) {
                if done.wait(Some(fd), None) {
                    ended.store(true, Ordering::Release);
                    changed.nudge();
                }
            }
        });
        let streamed = stream_view(&pinned.0, &changed, &ended, &mut reading, stream, started);
        ended.store(true, Ordering::Release);
        done.poke();
        streamed
    })
}
/// What one stream reads, written as the view changes, until it closes.
fn stream_view(
    serve: &ViewLease,
    changed: &Changed,
    ended: &AtomicBool,
    reading: &mut Reading,
    stream: &mut Stream,
    started: &mut bool,
) -> Result<()> {
    let mut open = false;
    while cancel::check(&cancel::CANCELLED).is_ok() {
        // A client that went away holds no connection and has seen nothing
        // of what comes next.
        if ended.load(Ordering::Acquire) || http::gone(stream) {
            break;
        }
        let since = changed.version();
        // A skipped maintenance try_lock must be woken after EVERY fold, not
        // only when this long-lived stream eventually releases its outer pin.
        let fold = serve.clone();
        {
            let mut view = lock(&fold);
            view.connected()?;
            view.watched(&fold);
        }
        // The view is current before the client hears the stream is open:
        // what it does next reaches the view's watch.
        if !std::mem::replace(&mut open, true) {
            *started = true;
            http::view_events(stream)?;
        }
        let frames = (lock(&fold)).frames(reading)?;
        drop(fold);
        let sent = !frames.is_empty();
        if sent {
            for frame in frames {
                stream.write_all(&frame)?;
            }
            // This flush advances no recovery generation. Only an authenticated
            // page application ACK retires retained delivery.
            stream.flush()?;
        }
        // More means bounded source progress is ready, even when every
        // consumed live line was filtered and no public frame was emitted.
        if reading.more {
            continue;
        }
        // The stream waits outside the view's lock until the view changes.
        if !changed.wait(since, ended, PING) && !ended.load(Ordering::Acquire) {
            // Nothing new for a while: the client must know lh is there.
            stream.write_all(b": ping\n\n")?;
        }
    }
    Ok(())
}
impl Drop for View {
    fn drop(&mut self) {
        // A weak worker still owns its Client while it is blocked, so it is closed
        // explicitly when eviction drops the adapter, rather than waiting for WATCH.
        self.unwatch();
    }
}
impl View {
    /// One Watch per attachment, including busy adapters without SSE readers.
    /// Only actual streams may claim orphaned inputs.
    fn watched(&mut self, serve: &SharedView) {
        if self.closed {
            return;
        }
        let Some(client) = &self.client else {
            return;
        };
        if self.watch.as_ref().is_some_and(|watch| watch.same(client)) {
            return;
        }
        self.unwatch();
        // What holds now, before the first wait. An idle cache-only adapter
        // can detach immediately without even starting a watch worker.
        self.applied();
        self.follow();
        if self.streams == 0 && !self.busy && Arc::strong_count(serve) == 2 {
            return;
        }
        let Some(client) = &self.client else {
            return;
        };
        let watch = Arc::new(client.watcher());
        self.watch = Some(watch.clone());
        let weak = Arc::downgrade(serve);
        let wake = self.maintenance.clone();
        let spawned = std::thread::Builder::new()
            .name("serve-watch".into())
            .spawn(move || {
                watching(&weak, &watch, wake, |since, claim| {
                    watch.watch_deferred(since, claim)
                })
            });
        if let Err(error) = spawned {
            self.unwatch();
            self.apply(Err(error.into()));
            self.changed.bump();
        }
    }
    /// End this exact watch; a replacement on the same Client is distinct.
    fn unwatch(&mut self) {
        if let Some(watch) = self.watch.take() {
            watch.close_watch();
        }
    }
}
/// Upgrades only while folding, never across the blocking owner wait. The internal pin
/// is released before maintenance is notified, including on stale and error paths.
fn watching(
    weak: &std::sync::Weak<Mutex<View>>,
    watch: &Arc<Client>,
    wake: Option<Arc<Wake>>,
    mut read: impl FnMut(u64, bool) -> Result<(u64, lh_host::client::Status)>,
) {
    let current = |view: &View| {
        view.watch
            .as_ref()
            .is_some_and(|own| Arc::ptr_eq(own, watch))
    };
    let mut since = 0;
    loop {
        let Some(view) = weak.upgrade() else { return };
        let serve = ViewLease {
            view: Some(view),
            wake: wake.clone(),
        };
        let (claim, before) = {
            let view = lock(&serve);
            if !current(&view) {
                return;
            }
            (view.streams > 0, view.admissions)
        };
        drop(serve);
        let mut answer = read(since, claim);
        let Some(view) = weak.upgrade() else { return };
        let serve = ViewLease {
            view: Some(view),
            wake: wake.clone(),
        };
        let mut view = lock(&serve);
        // The raw reply has consumed nothing, so observation is serialized with
        // foreground status application, fencing both the exact client and the authority
        // before any cursor, offer or observed run is touched.
        let attached = view
            .client
            .as_ref()
            .is_some_and(|client| client.same(watch) && client.incarnation == watch.incarnation);
        let mut ended = !current(&view) || !attached;
        let mut changed = false;
        if let Ok((version, status)) = &mut answer {
            if attached && status.incarnation == watch.incarnation {
                if !ended && view.admissions == before && *version != since {
                    watch.observe_status(status);
                } else {
                    // A same-client retired or admission-obsolete reply may salvage
                    // warnings, but it never regresses run or offered metadata.
                    watch.observe_warnings(status);
                }
                changed = view.retain_warnings(&mut status.warnings);
            } else {
                ended = true;
            }
        }
        if !ended {
            if view.admissions != before {
                // The next watch must observe the newer admission boundary.
                since = 0;
            } else {
                match answer {
                    Ok((version, status)) => {
                        let fresh = version != since;
                        since = version;
                        if fresh {
                            view.apply(Ok(status));
                            view.follow();
                            changed = true;
                        }
                    }
                    Err(error) => {
                        view.apply(Err(error));
                        changed = true;
                        ended = true;
                    }
                }
            }
        }
        if changed {
            view.changed.bump();
        }
        drop(view);
        drop(serve);
        if ended {
            return;
        }
    }
}
/// A request changed what this server holds, so the streams read it now.
fn woken(view: &Arc<Mutex<View>>) {
    let view = lock(view);
    view.changed.bump();
    if let Some(wake) = &view.maintenance {
        wake.poke();
    }
}

/// Public argument choices use the same native host builders. The browser's existing
/// profile boundary is an allowlist, never a second row formatter.
fn choices(serve: &SharedView, name: &str, stream: &mut Stream) -> Result<()> {
    let mut serve = lock(serve);
    serve.connected()?;
    serve.applied();
    let View {
        cfg,
        config_path,
        sessions,
        path,
        client,
        ..
    } = &mut *serve;
    let mut rows = view::choices(cfg, config_path, sessions, path, client.as_ref(), name)?;
    if name == "session" {
        // Choice rows intentionally contain no private settings, and one separately
        // bounded metadata pass keeps the established public profile filter.
        let allowed = file::missing(session::list::inventory(sessions, 64))?;
        rows.retain(|row| {
            web_id(&row.value)
                && allowed.as_ref().is_some_and(|inventory| {
                    inventory.entries.iter().any(|entry| {
                        entry.id == row.value
                            && entry
                                .settings
                                .as_ref()
                                .is_none_or(|settings| settings.profile == cfg.name)
                    })
                })
        });
    }
    http::json(stream, 200, &rows)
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
        let from = (command.name == "new")
            .then(|| lock(serve).shell().cloned())
            .flatten();
        let id = server.navigation(
            Command {
                name: command.name,
                arg: command.arg.clone(),
            },
            from,
        )?;
        return http::json(
            stream,
            200,
            &json!({"ok": true, "reload": false, "navigate": page(&id)}),
        );
    }
    let mut serve = lock(serve);
    // Help and a fresh name need no attachment, but a command with execution or log
    // preconditions must observe the authority even when this adapter was idle.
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
            // A different browser may have advanced this adapter, so this requires
            // equality with the caller's observation and then keeps rewind's own writer and
            // log checks rather than substituting that newer seen.
            if serve.seen != Some(target.seen) {
                return Err(Error::new("SessionChanged"));
            }
            let prompt = rewind(&mut serve, command.arg)?;
            return http::json(
                stream,
                200,
                &json!({"ok": true, "reload": false, "rewound": prompt}),
            );
        }
        Some(Command {
            name: "shell",
            arg: None,
        }) => {
            let shell = serve.shell().ok_or(Error::new("ShellMissing"))?;
            let prompt = format!("/shell\n{}", shell.text());
            return http::json(
                stream,
                200,
                &json!({"ok": true, "reload": false, "rewound": prompt}),
            );
        }
        Some(command) if command.name == "compact" => {
            serve.idle()?;
            let target = asked.target.as_ref().ok_or(Error::new("InvalidArgument"))?;
            serve.admit(Task::Compact(command.arg), target, true)?;
            (false, None)
        }
        Some(command) => (serve.command(command)?, None),
        None => {
            let target = asked.target.as_ref().ok_or(Error::new("InvalidArgument"))?;
            (
                false,
                Some(serve.admit(Task::Prompt(asked.text), target, false)?),
            )
        }
    };
    http::json(
        stream,
        200,
        &json!({"ok": true, "reload": reload, "receipt": receipt.as_ref().and_then(|a| a.receipt.as_ref()), "queued": receipt.as_ref().map(|a| a.queued),
        "log_end": receipt.as_ref().and_then(|a| a.log_end),
        "incarnation": serve.client.as_ref().map(|client| &client.incarnation), "run": serve.run,
            "seen": serve.seen.unwrap_or(0)}),
    )
}
/// Deferred destination identity. Public Record reads, never private Frame or Message,
/// supply the scratch, and this view caches no full record or link.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceLink {
    revision: [u64; 2],
    #[serde(default)]
    live: Option<lh_core::projection::LiveSource>,
    origin: lh_front::line::Origin,
    cell: Option<usize>,
    ordinal: usize,
}
fn source_link(serve: &SharedView, target: SourceLink, stream: &mut Stream) -> Result<()> {
    let client = lock(serve).client()?;
    if target.origin.index == u64::MAX {
        // A live row's link is resolved from the source the owner issued
        // with the view's own window; one it no longer holds names a row
        // that moved, and the page keeps no link rather than a wrong one.
        let source = target.live.ok_or(Error::new("SessionChanged"))?;
        if source.revision != target.revision
            || source.run != target.origin.source.slot
            || source.start != target.origin.source.start
            || source.at != target.origin.source.end
        {
            return Err(Error::new("SessionChanged"));
        }
        let mut replay =
            lh_front::replay::Replay::link(source, target.origin.row, target.cell, target.ordinal)?;
        while let Some(read) = replay.need() {
            let fragment = match client.read(read) {
                lh_core::projection::Answer::Done(fragment) => fragment,
                lh_core::projection::Answer::Stale(_) => {
                    return Err(Error::new("SessionChanged"));
                }
                lh_core::projection::Answer::Fatal(error) => return Err(error),
            };
            replay.give(fragment, Default::default())?;
        }
        return http::json(stream, 200, &json!({"href": replay.finish_link()?}));
    }
    let (source, record) = match client.display_record(target.revision, target.origin.index) {
        lh_core::projection::Answer::Done(record) => record,
        lh_core::projection::Answer::Stale(_) => return Err(Error::new("SessionChanged")),
        lh_core::projection::Answer::Fatal(error) => return Err(error),
    };
    // A forwarded source has start0 (unknown), but its applied end is exact.
    if source.end != target.origin.source.end
        || source.slot != target.origin.source.slot
        || (target.origin.source.start != 0 && source.start != target.origin.source.start)
    {
        return Err(Error::new("SessionChanged"));
    }
    let href = lh_front::Core::resolve_display_link(
        record,
        target.origin.row,
        target.cell,
        target.ordinal,
    )
    .ok_or(Error::new("SessionChanged"))?;
    http::json(stream, 200, &json!({"href": href}))
}

/// `POST /answer`: the answer to a call that waits.
fn answer_request(serve: &Arc<Mutex<View>>, answer: Answer, stream: &mut Stream) -> Result<()> {
    let choice = match answer.choice {
        Choice::Allow => Approval::AllowOnce,
        Choice::Deny => Approval::Deny,
        Choice::Cancel => Approval::Cancelled,
    };
    let client = {
        let mut serve = lock(serve);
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
        let mut serve = lock(serve);
        serve.connected()?;
        serve.applied();
        serve
            .client
            .as_ref()
            .filter(|client| client.incarnation == target.incarnation)
            .filter(|_| serve.run == Some(target.run))
            .cloned()
    };
    let (running, children) = match client.map(|client| client.stop(target.run)).transpose()? {
        Some(Stop::Stopped) => (true, 0),
        Some(Stop::Waiting { children }) => (true, children),
        _ => (false, 0),
    };
    http::json(stream, 200, &json!({"ok": running, "children": children}))
}
/// `GET /artifact/NAME`: what a call's output was saved as, in this session. Only the
/// names lh gives its own files are served, so no request can reach another file.
fn artifact(serve: &Arc<Mutex<View>>, name: &str, stream: &mut Stream) -> Result<()> {
    let number = name
        .strip_prefix("tool-")
        .and_then(|rest| rest.strip_suffix(".bin"))
        .filter(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        .ok_or(Error::new("NotFound"))?;
    let path = lock(serve).path.join(format!("tool-{number}.bin"));
    let bytes = file::read_bytes(&path, ARTIFACT_LIMIT)?;
    http::reply(stream, 200, "text/plain; charset=utf-8", &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::{Message, Role};
    use lh_host::client::FRAME;
    use lh_runtime::testing::start as begin;
    use lh_testkit::{HANG, Peer, call, chat, config, records, response, tempdir, write};
    use serde_json::Value;
    use std::{
        cell::{Cell, RefCell},
        io::{BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        sync::atomic::{AtomicBool, Ordering},
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    fn offline_view(dir: &Path) -> View {
        let config_path = dir.join("config.json");
        write(
            &config_path,
            config(json!({
                "endpoint": "http://127.0.0.1:1", "allow_http": true, "model": "fixture",
            })),
        );
        let cfg = loaded(&config_path);
        let sessions = dir.join("sessions");
        file::create_dir(&sessions).unwrap();
        View::new(
            cfg,
            &config_path,
            &sessions,
            Some(&sessions.join("warm-view")),
            None,
            Clock::test(None),
            lh_runtime::START,
        )
        .unwrap()
    }
    /// The configuration at `path`, its new sessions' shell chosen: no test
    /// runs the profile's `shell` command for every view it opens.
    fn loaded(path: &Path) -> Config {
        let mut cfg = Config::load(path, None).unwrap();
        cfg.shell = Some(vec!["/bin/sh".into(), "-c".into()].try_into().unwrap());
        cfg
    }
    fn begun(path: &Path, cfg: &Config) -> session::Session {
        let (mut log, _) = session::Session::open(path).unwrap();
        let shell = vec!["/bin/sh".into(), "-c".into()].try_into().unwrap();
        let header = lh_core::record::Header {
            shell,
            created_ms: 0,
        };
        log.start(header, lh_config::settings::frame(cfg, &[]))
            .unwrap();
        log
    }
    fn browser(width: u16, height: u16) -> lh_front::View {
        let size = lh_front::Size { width, height };
        lh_front::View::new(Default::default(), Default::default(), size)
    }
    fn shown(browser: &lh_front::View, text: &str) -> usize {
        let window = browser.core.window();
        window.iter().filter(|row| row.text() == text).count()
    }
    fn rewired(event: AuthorityEvent) -> AuthorityEvent {
        json::parse(&json::encode(&event, FRAME).unwrap()).unwrap()
    }
    fn cells(browser: &lh_front::View) -> impl Iterator<Item = &lh_front::line::Cell> {
        let rows = browser.core.window().iter();
        rows.filter_map(|row| match &row.kind {
            lh_front::RowKind::Table { cells, .. } => Some(cells),
            _ => None,
        })
        .flatten()
    }
    #[test]
    fn a_seed_fragment_refused_between_the_head_and_its_rows_starts_the_head_again() {
        let tmp = tempdir();
        let mut serve = offline_view(tmp.path());
        let mut log = begun(&serve.path, &serve.cfg);
        for (role, text) in [(Role::User, "ask"), (Role::Assistant, "answer")] {
            log.append(Record::Message {
                input: None,
                message: Message::text(role, text.into()),
            })
            .unwrap();
        }
        drop(log);
        let mut reading = Reading::new(Cursor::default());
        let pieces = serve.snapshot(&mut reading, "offline", false).unwrap();
        let Some(AuthorityEvent::Snapshot(snapshot)) = pieces.first().map(|piece| &piece.1) else {
            panic!("a snapshot starts the reading");
        };
        let (revision, records) = (snapshot.head.revision, snapshot.head.records);
        assert!(records > 0 && reading.seed.is_some(), "rows to materialize");
        // Another view keeps one of the two messages: the rows this seed names
        // are not the records their index holds, so the owner refuses the
        // fragment instead of serving a row the client cannot name.
        let other = terminal(&serve);
        let facts = other.facts().settled().unwrap();
        other
            .edit(
                &facts,
                Some(vec![
                    lh_host::client::EditEntry::Keep(0),
                    lh_host::client::EditEntry::Keep(1),
                ]),
                None,
            )
            .unwrap();
        let pieces = serve.materialize(&mut reading, "offline").unwrap();
        let Some(AuthorityEvent::Reset { snapshot }) = pieces.first().map(|piece| &piece.1) else {
            panic!("a refused seed starts the head again");
        };
        assert_ne!(snapshot.head.revision, revision, "the new head");
        assert!(snapshot.head.records > 0, "the new head has rows to read");
        assert!(reading.seed.is_some(), "and materializes that head");
    }

    #[test]
    fn another_views_edit_replaces_the_streams_window_instead_of_showing_as_a_record() {
        let tmp = tempdir();
        let mut serve = offline_view(tmp.path());
        // A receiving stream claims the session, so the status names the
        // length it may follow, and the view is attached before it reads.
        serve.streams = 1;
        serve.connected().unwrap();
        let mut log = begun(&serve.path, &serve.cfg);
        for (role, text) in [(Role::User, "ask"), (Role::Assistant, "answer")] {
            log.append(Record::Message {
                input: None,
                message: Message::text(role, text.into()),
            })
            .unwrap();
        }
        drop(log);
        let mut reading = Reading::new(Cursor::default());
        // The connection reads the session whole first.
        for _ in 0..8 {
            if serve.reading(&mut reading).unwrap().is_empty() {
                break;
            }
        }
        let other = terminal(&serve);
        let facts = other.facts().settled().unwrap();
        other
            .edit(
                &facts,
                Some(vec![
                    lh_host::client::EditEntry::Keep(0),
                    lh_host::client::EditEntry::Keep(1),
                ]),
                None,
            )
            .unwrap();
        // What a stream does at the top of every step: the status it acts on
        // is read again, so the edit is inside the length it follows.
        serve.applied();
        let pieces = serve.reading(&mut reading).unwrap();
        assert!(
            matches!(
                pieces.first().map(|piece| &piece.1),
                Some(AuthorityEvent::Reset { .. })
            ),
            "the head goes out, not the record"
        );
        assert!(
            !pieces.iter().any(|piece| matches!(
                &piece.1,
                AuthorityEvent::Recorded {
                    record: Recorded::Edit { .. },
                    ..
                }
            )),
            "a page cannot fold an edit record"
        );
        assert!(reading.seed.is_some(), "and its rows follow");
    }

    #[test]
    fn a_head_refused_again_and_again_waits_for_the_log_to_stand_still() {
        let tmp = tempdir();
        let mut serve = offline_view(tmp.path());
        serve.streams = 1;
        let mut log = begun(&serve.path, &serve.cfg);
        for (role, text) in [(Role::User, "ask"), (Role::Assistant, "answer")] {
            log.append(Record::Message {
                input: None,
                message: Message::text(role, text.into()),
            })
            .unwrap();
        }
        drop(log);
        serve.connected().unwrap();
        let mut reading = Reading::new(Cursor::default());
        serve.snapshot(&mut reading, "offline", false).unwrap();
        assert!(reading.seed.is_some(), "rows to materialize");
        let other = terminal(&serve);
        let edit = || {
            let facts = other.facts().settled().unwrap();
            other
                .edit(
                    &facts,
                    Some(vec![
                        lh_host::client::EditEntry::Keep(0),
                        lh_host::client::EditEntry::Keep(1),
                    ]),
                    None,
                )
                .unwrap();
        };
        // Each head is refused by an edit that lands before its first part.
        for _ in 0..RESEEDS {
            edit();
            serve.applied();
            let pieces = serve.reading(&mut reading).unwrap();
            assert!(
                matches!(
                    pieces.first().map(|piece| &piece.1),
                    Some(AuthorityEvent::Reset { .. })
                ),
                "a refused head is replaced"
            );
            assert!(reading.more, "and its rows follow at once");
        }
        // One more, and the connection waits: it keeps the window it shows and
        // the seed it could not read, and sends no record of the log again.
        edit();
        serve.applied();
        let pieces = serve.reading(&mut reading).unwrap();
        assert!(pieces.is_empty(), "no reset it cannot materialize");
        assert!(!reading.more, "the stream waits");
        assert!(reading.seed.is_some(), "the unread seed is kept");
        // The next change is tried afresh.
        edit();
        serve.applied();
        let pieces = serve.reading(&mut reading).unwrap();
        assert!(
            matches!(
                pieces.first().map(|piece| &piece.1),
                Some(AuthorityEvent::Reset { .. })
            ),
            "the cap bounds one run, not the connection"
        );
    }

    fn seeded(client: &Client, seed: &mut lh_core::projection::Seed, core: &mut lh_front::Core) {
        while let Some((index, offset)) = seed.pending() {
            let fragment = (client.display_fragment(seed.head.revision, index, offset))
                .settled()
                .unwrap();
            let source = fragment.source;
            if let Some(record) = seed.push(fragment).unwrap() {
                core.seed_display(record, &seed.head, index, source, Default::default());
            }
        }
    }
    fn watched(view: &mut View) -> Arc<Client> {
        view.connected().unwrap();
        let watch = Arc::new(view.client.as_ref().unwrap().watcher());
        view.watch = Some(watch.clone());
        watch
    }
    fn terminal(state: &View) -> Client {
        let (cfg, clock) = (&state.cfg, state.clock.clone());
        Client::open(cfg, &state.path, &state.sessions, None, clock, state.start).unwrap()
    }
    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + HANG;
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            thread::yield_now();
        }
    }
    fn runtime(dir: &Path) -> bool {
        lh_host::client::socket_path(dir).unwrap().exists()
    }
    fn inert(dir: &Path) {
        assert!(!runtime(dir));
        assert_eq!(std::fs::read_dir(dir.join("sessions")).unwrap().count(), 0);
    }
    fn fill(server: &Serve) {
        for _ in 0..VIEW_LIMIT {
            server.reserve(None, None).unwrap();
        }
    }
    fn capability(access: &Access) -> String {
        let Access::Local { capability, .. } = access else {
            unreachable!()
        };
        capability.header()
    }

    #[test]
    fn embedded_wasm_routes_share_the_same_storage_owner() {
        let (_, served) = asset_bytes("lh.wasm").unwrap();
        assert!(std::ptr::eq(served, WASM));
        match wasm_asset() {
            Some(browser) => assert!(std::ptr::eq(browser, served)),
            None => assert!(served.is_empty()),
        }
    }

    #[test]
    fn idle_warming_changes_emit_a_status_without_any_log_or_live_event() {
        let tmp = tempdir();
        let mut serve = offline_view(tmp.path());
        let mut reading = Reading::new(Cursor::default());
        assert_eq!(serve.frames(&mut reading).unwrap().len(), 2);
        assert!(serve.frames(&mut reading).unwrap().is_empty());
        serve.warming = lh_core::warming::Status {
            state: lh_core::warming::State::Scheduled,
            reason: Some("idle window".into()),
            next_at_ms: Some(2_000),
            decision: None,
        };
        let frames = serve.frames(&mut reading).unwrap();
        assert_eq!(frames.len(), 1);
        let line = std::str::from_utf8(&frames[0]).unwrap();
        let event: AuthorityEvent =
            serde_json::from_str(line.trim().strip_prefix("data: ").unwrap()).unwrap();
        assert!(
            matches!(event, AuthorityEvent::Status { busy: false, warming, .. }
            if warming == serve.warming)
        );
        assert!(serve.frames(&mut reading).unwrap().is_empty());
        cache(&mut serve, None).unwrap();
        let expected = lh_front::state::cache_diagnostic(
            &serve.warming,
            &lh_core::usage::UsageTotal::default(),
            0,
            serve.clock.wall_ms(),
        );
        assert_eq!(serve.notes.last().unwrap().1, expected);
    }

    #[test]
    fn the_snapshot_head_and_cache_carry_the_whole_logs_totals_past_the_window() {
        use lh_core::{
            record::{Attempt, REPLAY_LIMIT, Warm},
            usage::Usage,
            warming::Phase,
        };
        let tmp = tempdir();
        let mut serve = offline_view(tmp.path());
        let mut log = begun(&serve.path, &serve.cfg);
        let warm = Warm {
            at_ms: 10,
            phase: Phase::Idle,
            source: log.bytes(),
            exchange: Attempt {
                attempt: 1,
                http_status: 200,
                usage: Some(
                    Usage::parse(&json!({
                        "prompt_tokens": 100, "completion_tokens": 1, "cost": 0.25,
                    }))
                    .unwrap(),
                ),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            },
        };
        for _ in 0..REPLAY_LIMIT + 3 {
            log.append(Record::Warm(warm.clone())).unwrap();
        }
        drop(log);
        // The head is the view's one fold of the whole log; the bounded
        // tail leaves warms out, the totals none.
        let path = serve.path.clone();
        let full = || session::history(&path, &cancel::CANCELLED).unwrap();
        let mut reading = Reading::new(Cursor::default());
        let pieces = serve.snapshot(&mut reading, "offline", false).unwrap();
        let Some(AuthorityEvent::Snapshot(snapshot)) = pieces.first().map(|piece| &piece.1) else {
            panic!("a snapshot starts the reading");
        };
        let snapshot = snapshot.clone();
        assert_eq!(reading.cursor.log, 0, "a descriptor is not materialization");
        let seed_end = snapshot.head.end;
        assert_eq!(snapshot.head.warm_requests, REPLAY_LIMIT + 3);
        assert_eq!(snapshot.head.warming, full().warming);
        let mut browser = browser(80, 24);
        browser.apply(AuthorityEvent::Snapshot(snapshot));
        while reading.seed.is_some() {
            for piece in serve.materialize(&mut reading, "offline").unwrap() {
                if let AuthorityEvent::Projection { fragment } = piece.1 {
                    let wire = json::encode(&AuthorityEvent::Projection { fragment }, FRAME);
                    let wire = wire.unwrap();
                    assert!(std::str::from_utf8(&wire).unwrap().contains("\"bytes\":\""));
                    browser.apply(json::parse(&wire).unwrap());
                }
            }
        }
        assert_eq!(reading.cursor.log, seed_end);
        browser.apply(serve.status());
        browser.apply(serve.status());
        assert_eq!(browser.core.warming_usage, full().warming);
        assert_eq!(browser.core.warm_requests, REPLAY_LIMIT + 3);
        assert_eq!(browser.core.usage, lh_core::usage::UsageTotal::default());
        // A later warm: the view adds the record, and `/cache` reads the
        // view's fold, which equals the whole log's.
        let end = serve
            .client
            .as_ref()
            .unwrap()
            .fixture(vec![Record::Warm(warm.clone())])
            .unwrap()
            .end;
        browser.apply(AuthorityEvent::Recorded {
            at: end,
            record: Recorded::Warm(warm),
        });
        assert_eq!(browser.core.warming_usage, full().warming);
        assert_eq!(browser.core.warm_requests, REPLAY_LIMIT + 4);
        cache(&mut serve, None).unwrap();
        let expected = lh_front::state::cache_diagnostic(
            &serve.warming,
            &full().warming,
            full().warm_requests,
            serve.clock.wall_ms(),
        );
        assert_eq!(serve.notes.last().unwrap().1, expected);
        assert_eq!(
            serve.owner_facts.as_ref().unwrap().warm_requests,
            REPLAY_LIMIT + 4
        );
    }

    #[test]
    fn warm_twenty_mib_seed_completes_every_giant_fragment_before_publishing_a_cursor() {
        use lh_core::conversation::TEXT_LIMIT;
        let tmp = tempdir();
        let mut serve = offline_view(tmp.path());
        let mut log = begun(&serve.path, &serve.cfg);
        log.append(Record::Settings(serve.settings())).unwrap();
        log.append(said("FIRST PROMPT")).unwrap();
        let dense = "dense history\n".repeat(TEXT_LIMIT / 14);
        for _ in 0..21 {
            log.append(replied(&dense)).unwrap();
        }
        let giant = "\u{1b}".repeat(TEXT_LIMIT - 64);
        let giant = format!("|GIANT-BEGIN{giant}GIANT-END|\n|---|\n");
        log.append(replied(&giant)).unwrap();
        let captured = log.bytes();
        assert!(captured > 20 * 1024 * 1024);
        drop(log);
        // Warm the actual resident owner, not just its runtime socket.
        let physical = session::physical::measured::Observer::new(&serve.path);
        serve.connected().unwrap();
        assert_eq!(
            serve
                .client
                .as_ref()
                .unwrap()
                .facts()
                .settled()
                .unwrap()
                .end,
            captured
        );
        assert_eq!(physical.counts().validation, captured);
        let warm_physical = session::physical::measured::Observer::new(&serve.path);
        let mut reading = Reading::new(Cursor::default());
        let mut browser = browser(40, 12);
        let mut steps = 0;
        let mut fragments = 0;
        let mut seam = None;
        let mut checked_fences = false;
        let mut split_escape = false;
        while !reading.started || reading.seed.is_some() {
            let frames = serve.frames(&mut reading).unwrap();
            for bytes in frames {
                let text = std::str::from_utf8(&bytes).unwrap();
                if reading.seed.is_some() {
                    assert!(!text.lines().any(|line| line.starts_with("id:")));
                }
                for data in text.lines().filter_map(|line| line.strip_prefix("data: ")) {
                    let event: AuthorityEvent = json::parse(data.as_bytes()).unwrap();
                    if let AuthorityEvent::Projection { fragment } = &event {
                        fragments += 1;
                        assert!(data.contains("\"bytes\":\""));
                        assert!(data.len() <= lh_host::client::FRAME);
                        assert!(fragment.bytes.len() <= lh_core::projection::FRAGMENT_BYTES);
                        let end = fragment.offset + fragment.bytes.len() as u64;
                        assert!(end <= lh_core::projection::ASSEMBLY_BYTES as u64);
                        assert!(
                            fragment
                                .next
                                .is_none_or(|next| { next == end && !fragment.bytes.is_empty() })
                        );
                        let at =
                            |offset| (fragment.revision, fragment.index, fragment.source, offset);
                        assert_eq!(at(fragment.offset), seam.unwrap_or(at(0)));
                        seam = fragment.next.map(at);
                        if fragment.next.is_some() {
                            split_escape |= ["\\", "\\u", "\\u0", "\\u00", "\\u001"]
                                .iter()
                                .any(|suffix| fragment.bytes.ends_with(suffix.as_bytes()));
                        }
                        // Bad serialized continuations cannot consume the valid
                        // seam or fold rows. The original part follows them.
                        if !checked_fences && fragment.offset != 0 {
                            let before = (browser.core.body_bytes, browser.core.window().len());
                            for field in ["revision", "index", "source", "offset", "next"] {
                                let mut bad = fragment.clone();
                                match field {
                                    "revision" => bad.revision[0] ^= 1,
                                    "index" => bad.index += 1,
                                    "source" => bad.source.slot ^= 1,
                                    "offset" => bad.offset += 1,
                                    _ => bad.next = Some(bad.offset),
                                }
                                let expected = "ProjectionFragment";
                                browser
                                    .apply(rewired(AuthorityEvent::Projection { fragment: bad }));
                                assert_eq!(browser.core.message, expected, "{field} fence");
                                assert_eq!(
                                    (browser.core.body_bytes, browser.core.window().len()),
                                    before,
                                    "{field} changed seed rows"
                                );
                            }
                            checked_fences = true;
                        }
                    }
                    browser.apply(event);
                }
            }
            steps += 1;
            assert!(steps <= lh_core::projection::ASSEMBLY_BYTES / (2 * 1024 * 1024) + 2);
            if reading.seed.is_some() {
                assert_eq!(reading.cursor.log, 0);
            }
        }
        // The giant genuinely crossed service quanta, a real continuation
        // exercised every seed fence, a JSON escape crossed an actual
        // fragment seam, and the final wire record was completely assembled.
        let crossed = steps > 1 && fragments > 32;
        assert_eq!(
            (crossed, checked_fences, split_escape, seam),
            (true, true, true, None)
        );
        assert_eq!(reading.cursor.log, captured);
        assert_eq!(warm_physical.counts().validation, 0);
        assert!(
            warm_physical.counts().views() <= 4 * 1024 * 1024 + 512 * 1024,
            "completed attach includes all physical reads: {:?}",
            warm_physical.counts()
        );
        assert!(browser.core.body_bytes <= 4 * 1024 * 1024);
        let text: String = cells(&browser).map(|cell| cell.line.text()).collect();
        assert!(text.contains("GIANT-END"));
        assert!(
            !text.contains("GIANT-BEGIN"),
            "the evicted prefix is not retained by an adapter"
        );
        assert!(
            text.contains("\\u{1b}"),
            "controls remain escaped, not executed"
        );
        let mut previous = browser.core.origin().unwrap().part;
        assert!(previous > 0);
        let client = serve.client.as_ref().unwrap();
        loop {
            let seam = browser.core.origin().unwrap();
            if seam.part == 0 {
                break;
            }
            let descriptor = client
                .before(browser.core.display.unwrap().0, seam.index + 1)
                .settled()
                .unwrap();
            let mut seed = lh_core::projection::Seed::new(descriptor).unwrap();
            let mut older = lh_front::Core::new(Default::default(), 2 * 1024 * 1024);
            older.seed_begin(
                &mut lh_front::Local::default(),
                &seed.head,
                &lh_front::state::Program::default(),
            );
            older.seed_before(seam);
            seeded(client, &mut seed, &mut older);
            older.seed_end(&seed.head, None);
            browser.core.prepend(older, 0);
            let at = browser.core.origin().unwrap();
            assert!(at.part < previous);
            previous = at.part;
            assert!(browser.core.body_bytes <= 4 * 1024 * 1024);
        }
        let begins = |cell: &lh_front::line::Cell| cell.line.text().starts_with("GIANT-BEGIN");
        assert!(cells(&browser).any(|cell| cell.offset == 0 && begins(cell)));
        let start = client.seed().settled().unwrap();
        let mut seed = lh_core::projection::Seed::new(start.head).unwrap();
        browser.core.seed_begin(
            &mut browser.local,
            &seed.head,
            &lh_front::state::Program::default(),
        );
        seeded(client, &mut seed, &mut browser.core);
        browser.core.seed_end(&seed.head, None);
        assert!(!browser.core.detached);
        // The durable follower begins at the completed head, never at the
        // descriptor's zero cursor or the last continuation's source start.
        let after = client.fixture(vec![replied("AFTER-SEED")]).unwrap().end;
        serve.applied();
        for piece in serve
            .advance(
                &mut reading,
                &serve.client.as_ref().unwrap().incarnation.clone(),
            )
            .unwrap()
        {
            if let AuthorityEvent::Recorded { at, record } = piece.1 {
                assert!(at > captured);
                browser.apply(AuthorityEvent::Recorded { at, record });
            }
        }
        assert_eq!(reading.cursor.log, after);
        assert_eq!(shown(&browser, "AFTER-SEED"), 1);
    }

    #[test]
    fn browser_read_route_never_exposes_native_facts_frame_message_or_child_capabilities() {
        let (_tmp, peer, server) = served(Vec::new(), json!({}));
        for query in [
            lh_core::projection::Read::Facts,
            lh_core::projection::Read::Prompts {
                revision: [1, 2],
                total: 0,
                before: 1,
            },
            lh_core::projection::Read::Preview {
                frame: Box::new(lh_config::settings::frame(
                    &Config::load(&server.dir.join("config.json"), None).unwrap(),
                    &[],
                )),
                cost: None,
                media: Vec::new(),
            },
            lh_core::projection::Read::Frame {
                revision: [1, 2],
                offset: 0,
            },
            lh_core::projection::Read::Message {
                revision: [1, 2],
                index: 0,
                offset: 0,
            },
            lh_core::projection::Read::Child {
                name: "worker".into(),
            },
        ] {
            let (status, answer) = server.request(
                "POST",
                "/read",
                Some(&serde_json::to_string(&query).unwrap()),
            );
            assert_eq!(status, 400);
            assert_eq!(answer["error"], "InvalidArgument");
        }
        peer.finish();
    }

    #[test]
    fn a_page_read_that_is_refused_answers_the_head_not_an_error() {
        let (_tmp, peer, server) = served(Vec::new(), json!({}));
        let (status, head) = server.post("/read", &json!({ "kind": "head" }));
        assert_eq!(status, 200, "{head}");
        let captured = head["value"]["revision"].clone();
        let other = json!([
            captured[0].as_u64().unwrap_or_default(),
            1 + captured[1].as_u64().unwrap_or_default()
        ]);
        for revision in [captured.clone(), other] {
            let query = json!({
                "kind": "record",
                "revision": revision,
                "index": 0,
                "offset": 0,
            });
            let (status, answer) = server.post("/read", &query);
            assert_eq!(status, 200, "a refusal is answered, not failed: {answer}");
            assert_eq!(answer["kind"], "stale", "{answer}");
            assert_eq!(
                answer["value"]["revision"], captured,
                "the head that supersedes the read names this window"
            );
        }
        peer.finish();
    }

    struct Server {
        port: u16,
        authorization: String,
        host: String,
        id: String,
        stop: Arc<cancel::Flag>,
        dir: PathBuf,
        clock: Clock,
        /// The offset the last event stream ended at: the next one resumes
        /// there, as the client does with the id of the last event it read.
        at: RefCell<String>,
        /// Observe idle detachment without pinning the cached adapter.
        view: std::sync::Weak<Mutex<View>>,
    }
    impl Server {
        fn request(&self, method: &str, path: &str, body: Option<&str>) -> (u16, Value) {
            let mut body = body.unwrap_or("").to_owned();
            let path = self.scoped(path);
            // Happy-path helpers explicitly observe authority before submitting.
            // Race/validation tests use exchange/raw with a fixed payload.
            let observes = |text: &str| match text.strip_prefix('/') {
                None => true,
                Some(line) => command::parse(line, &Aliases::default())
                    .is_ok_and(|command| matches!(command.name, "compact" | "rewind")),
            };
            if method == "POST"
                && path.ends_with("/prompt")
                && let Ok(mut value) = serde_json::from_str::<Value>(&body)
                && value.get("target").is_none()
                && value["text"].as_str().is_some_and(observes)
            {
                value["target"] = target(&self.observation());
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
            if path.starts_with("/s/") {
                path.into()
            } else {
                format!("/s/{}{path}", self.id)
            }
        }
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
        fn prompted(&self, text: &str, mut answer: impl FnMut(&Value)) -> Vec<Value> {
            let open = || assert_eq!(self.prompt(text).0, 200);
            let act = |events: &[Value]| {
                if let Some(event) = events.last().filter(|event| event["type"] == "approval") {
                    answer(event);
                }
            };
            self.events(open, act, ended)
        }
        fn prompt(&self, text: &str) -> (u16, Value) {
            self.post("/prompt", &json!({ "text": text }))
        }
        fn post(&self, path: &str, body: &Value) -> (u16, Value) {
            self.request("POST", path, Some(&body.to_string()))
        }
        fn opened(&self, headers: &str) -> String {
            let (id, at, host) = (&self.id, self.at.borrow(), &self.host);
            format!("GET /s/{id}/view?from={at} HTTP/1.1\r\nhost: {host}\r\n{headers}\r\n")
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
            self.stream(&self.opened(""), legacy(), open, act, until)
        }
        /// The authority's stream, as a client reads it: the same place in
        /// the session, in the schema both front ends fold.
        fn view(
            &self,
            open: impl FnOnce(),
            act: impl FnMut(&[Value]),
            until: impl Fn(&[Value]) -> bool,
        ) -> Vec<Value> {
            let wire = |event: &Value| vec![event.clone()];
            self.stream(&self.opened(""), wire, open, act, until)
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
                "GET /s/{}/view HTTP/1.1\r\nhost: {}\r\nlast-event-id: {last}\r\n\r\n",
                self.id, self.host
            );
            self.stream(&request, legacy(), || {}, act, until)
        }
        fn stream(
            &self,
            request: &str,
            mut wire: impl FnMut(&Value) -> Vec<Value>,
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
                        let event: Value = serde_json::from_str(&data).unwrap();
                        data.clear();
                        // Each event is the last one once, however many one
                        // frame carries.
                        for event in wire(&event) {
                            events.push(event);
                            act(&events);
                        }
                    }
                    (None, None) => {}
                }
            }
            events
        }
        fn session(&self) -> PathBuf {
            self.dir.join("sessions").join(&self.id)
        }
        fn observation(&self) -> Value {
            view_state(&self.view.upgrade().expect("selected fixture view"))
        }
        fn recipient(&self) -> String {
            let (status, answer) = self.request("POST", "/receive", Some("null"));
            assert_eq!(status, 200, "{answer}");
            answer["recipient"].as_str().unwrap().to_owned()
        }
        fn runtime_view(&self) -> SharedView {
            self.view.upgrade().unwrap()
        }
        /// Control identity, observed before an action, never inside an
        /// endpoint as a fallback for omitted target fields.
        fn target(&self) -> Value {
            let list = self.observation();
            json!({"incarnation": list["incarnation"], "run": list["run"]})
        }
        fn other_view(&self) -> Client {
            let cfg = loaded(&self.dir.join("config.json"));
            let sessions = self.dir.join("sessions");
            let clock = self.clock.clone();
            Client::open(
                &cfg,
                &self.session(),
                &sessions,
                None,
                clock,
                lh_runtime::START,
            )
            .unwrap()
        }
        fn log(&self) -> Vec<Value> {
            records(&self.session().join("conversation.jsonl"))
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }
    fn remade(dir: &Path, url: &str, policy: Value, model: &str) {
        remade_wire(dir, url, policy, model, None);
    }
    fn remade_wire(dir: &Path, url: &str, policy: Value, model: &str, wire: Option<&str>) {
        let mut config = config(json!({
            "allow_http": true,
            "shell": "printf '%s\\n' /bin/sh -c",
            "endpoint": format!("{url}/model"),
            "model": model,
            "policy": policy,
        }));
        if let Some(wire) = wire {
            config["profiles"]["fixture"]["wire"] = json!(wire);
            // Claude needs a reply budget, and the other wires ignore one.
            config["profiles"]["fixture"]["max_tokens"] = json!(128);
        }
        write(&dir.join("config.json"), config);
    }
    fn server(dir: &Path, url: &str, policy: Value) -> Server {
        remade(dir, url, policy, "fixture");
        listen(dir)
    }
    fn listen(dir: &Path) -> Server {
        let path = dir.join("config.json");
        let cfg = loaded(&path);
        let (sessions, clock) = (dir.join("sessions"), Clock::test(None));
        let start = lh_runtime::START;
        let serve = Serve::new(cfg, &path, &sessions, None, None, clock.clone(), start).unwrap();
        let id = serve.initial.clone();
        let view = Arc::downgrade(&serve.view(&id).unwrap());
        let local = Local::bind(dir, "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = local.bound.ipv4.local_addr().unwrap().port();
        let authorization = local.capability.header();
        let host = local.host.clone();
        let stop = Arc::new(cancel::Flag::new(false));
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
    fn answer(event: &Value, choice: &str) -> Value {
        let (incarnation, run, id) = (&event["incarnation"], &event["run"], &event["id"]);
        json!({"incarnation": incarnation, "run": run, "id": id, "choice": choice})
    }
    fn run_of(event: &Value) -> Value {
        json!({"incarnation": event["incarnation"], "run": event["run"]})
    }
    fn target(state: &Value) -> Value {
        let (incarnation, run, seen) = (&state["incarnation"], &state["run"], &state["seen"]);
        json!({"incarnation": incarnation, "run": run, "seen": seen})
    }

    fn offline() -> (lh_testkit::TempDir, Serve) {
        let tmp = tempdir();
        let server = entry(tmp.path(), "http://127.0.0.1:1");
        (tmp, server)
    }
    fn entered(replies: Vec<Vec<u8>>) -> (lh_testkit::TempDir, Peer, Serve) {
        let (tmp, peer) = (tempdir(), Peer::start(replies));
        let server = entry(tmp.path(), &peer.url);
        (tmp, peer, server)
    }
    fn served(replies: Vec<Vec<u8>>, policy: Value) -> (lh_testkit::TempDir, Peer, Server) {
        let (tmp, peer) = (tempdir(), Peer::start(replies));
        let server = server(tmp.path(), &peer.url, policy);
        (tmp, peer, server)
    }
    fn entry(dir: &Path, url: &str) -> Serve {
        remade(dir, url, json!({}), "fixture");
        fresh_entry(dir)
    }
    fn fresh_entry(dir: &Path) -> Serve {
        let path = dir.join("config.json");
        let cfg = loaded(&path);
        let (sessions, clock) = (dir.join("sessions"), Clock::test(None));
        Serve::new(cfg, &path, &sessions, None, None, clock, lh_runtime::START).unwrap()
    }
    fn send(server: &Serve, method: &str, path: &str, payload: Option<Value>) -> (u16, Value) {
        let (status, body, _) = exchange(server, &Access::local(), method, path, payload);
        (status, body)
    }
    fn receiving(server: &Serve, access: &Access, requested: Option<&str>) -> String {
        let (status, answer, _) = exchange(
            server,
            access,
            "POST",
            &format!("/s/{}/receive", server.initial),
            Some(json!(requested)),
        );
        assert_eq!(status, 200, "{answer}");
        answer["recipient"].as_str().unwrap().to_owned()
    }

    /// Check a pending lifecycle event without sleeping or advancing the
    /// server's shared clock: readiness wins over this independent test due.
    fn lifecycle_ready(wake: &Wake) -> bool {
        let clock = Clock::test(None);
        clock.wait_on(wake, &[], Some(lh_core::Moment::from_millis(1)));
        clock.moment().millis() == 0
    }

    #[test]
    fn an_inert_initial_reservation_schedules_no_idle_maintenance() {
        let (_tmp, server) = offline();
        assert!(!lifecycle_ready(&server.maintenance));
        let _ = server.tick();
        assert!(!lifecycle_ready(&server.maintenance));
        assert!(!server.initial_path.exists());
        let views = server.views.lock().unwrap();
        let view = views.entries[&server.initial].0.lock().unwrap();
        assert!(view.client.is_none() && view.watch.is_none());
        assert_eq!(server.clock.moment().millis(), 0);
    }

    #[test]
    fn skipped_maintenance_is_woken_after_lookup_and_stream_pins_are_released() {
        let (_tmp, server) = offline();
        let lease = server.view(&server.initial).unwrap();
        let second = lease.clone();
        let weak = Arc::downgrade(&lease);
        let held = lease.lock().unwrap();
        let _ = server.tick(); // try_lock must not wait on this request.
        drop(held);
        assert!(!lifecycle_ready(&server.maintenance));
        drop(lease);
        assert!(lifecycle_ready(&server.maintenance));
        assert_eq!(weak.strong_count(), 2, "cache plus the second request only");
        let stream = Pinned::hold(&second, None).unwrap();
        let fold = stream.0.clone();
        let held = fold.lock().unwrap();
        let _ = server.tick();
        drop(held);
        // Drain earlier releases: this final fold release must notify even
        // while the outer stream stays alive and pinned.
        assert!(lifecycle_ready(&server.maintenance));
        drop(fold);
        assert!(lifecycle_ready(&server.maintenance));
        drop(second);
        assert!(lifecycle_ready(&server.maintenance));
        assert_eq!(weak.strong_count(), 2, "cache plus stream only");
        drop(stream);
        assert!(lifecycle_ready(&server.maintenance));
        assert_eq!(weak.strong_count(), 1, "notify after the final pin is gone");
        let _ = server.tick();
        assert!(!lifecycle_ready(&server.maintenance));
    }

    #[test]
    fn recipient_expiry_runs_without_http_and_renewal_keeps_independent_deadlines() {
        let (_tmp, server) = offline();
        let access = Access::local();
        let first = receiving(&server, &access, None);
        // Runtime startup may advance the shared fixture clock before receipt.
        let began = server.clock.moment().millis();
        assert!(
            lifecycle_ready(&server.maintenance),
            "insertion arms maintenance"
        );
        assert_eq!(server.tick(), Some(Duration::from_secs(300)));
        {
            let views = server.views.lock().unwrap();
            let state = views.entries[&server.initial].0.lock().unwrap();
            assert!(state.client.is_none(), "idle main attachment may detach");
            assert!(
                state.recipients.contains_key(&first),
                "receive-to-view gap survives"
            );
        }
        server.clock.advance(Duration::from_secs(100));
        let second = receiving(&server, &access, None);
        server.clock.advance(Duration::from_secs(100));
        assert_eq!(receiving(&server, &access, Some(&first)), first);
        assert!(
            lifecycle_ready(&server.maintenance),
            "renewal rearms maintenance"
        );

        // From here on there are no HTTP requests or explicit lifecycle pokes.
        // The actual maintenance loop advances only to its returned deadline.
        let stop = cancel::Flag::new(false);
        let done = AtomicBool::new(false);
        let waits = RefCell::new(Vec::new());
        http::maintain(
            &stop,
            &done,
            &|| {
                let due = server.tick();
                let views = server.views.lock().unwrap();
                let state = views.entries[&server.initial].0.lock().unwrap();
                if server.clock.moment().millis() == began + 400_000 {
                    assert!(state.recipients.contains_key(&first));
                    assert!(!state.recipients.contains_key(&second));
                }
                if state.recipients.is_empty() {
                    assert!(state.client.is_none());
                    stop.store(true, Ordering::Release);
                }
                due
            },
            |due| {
                let due = due.expect("a disconnected recipient has a finite deadline");
                waits.borrow_mut().push(due);
                server.clock.advance(due);
            },
        );
        assert_eq!(
            *waits.borrow(),
            [Duration::from_secs(200), Duration::from_secs(100)]
        );
        assert_eq!(server.clock.moment().millis(), began + 500_000);
        assert_eq!(
            server.tick(),
            None,
            "no idle interval after the final expiry"
        );
        server.shutdown();
    }

    #[test]
    fn named_http_stream_pins_only_its_recipient_and_gets_grace_after_teardown() {
        use std::os::unix::net::UnixStream;
        let (_tmp, server) = offline();
        let access = Access::local();
        let live = receiving(&server, &access, None);
        let abandoned = receiving(&server, &access, None);
        let Access::Local { capability, .. } = &access else {
            unreachable!()
        };
        let (mut client, mut stream) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(HANG)).unwrap();
        client.write_all(format!(
            "GET /s/{}/view HTTP/1.1\r\nhost: {}\r\nauthorization: {}\r\nx-lh-view: {live}\r\n\r\n",
            server.initial, access.host(), capability.header(),
        ).as_bytes()).unwrap();
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let request =
                    http::read(&mut stream, &|request| authorize(&access, request)).unwrap();
                route(&server, &access, request, Stream::Unix(stream)).unwrap();
            });
            let mut client = BufReader::new(client);
            let mut line = String::new();
            client.read_line(&mut line).unwrap();
            assert!(line.starts_with("HTTP/1.1 200 "), "{line}");
            loop {
                line.clear();
                assert!(client.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            // A complete first event proves this is a running SSE route, not
            // merely a fabricated global stream count or a token registration.
            loop {
                line.clear();
                assert!(client.read_line(&mut line).unwrap() > 0);
                if line == "\n" {
                    break;
                }
            }
            server.clock.advance(Duration::from_secs(600));
            let lease = server.view(&server.initial).unwrap();
            {
                let mut state = lease.lock().unwrap();
                assert_eq!(state.expire_recipients(), None);
                assert_eq!(state.recipients.len(), 1);
                assert!(!state.recipients.contains_key(&abandoned));
                assert_eq!(state.recipients[&live].streams, 1);
                assert_eq!(state.streams, 1);
            }
            // Two streams may temporarily share a capability during reconnect;
            // dropping one must neither retire it nor start its grace deadline.
            let overlap = Pinned::hold(&lease, Some(&live)).unwrap();
            assert_eq!(lease.lock().unwrap().recipients[&live].streams, 2);
            drop(overlap);
            assert_eq!(lease.lock().unwrap().recipients[&live].streams, 1);
            drop(lease);
            drop(client);
            worker.join().unwrap();
        });
        assert!(
            lifecycle_ready(&server.maintenance),
            "teardown rearms the deadline"
        );
        let lease = server.view(&server.initial).unwrap();
        {
            let mut state = lease.lock().unwrap();
            assert_eq!(state.streams, 0);
            assert_eq!(state.recipients[&live].streams, 0);
            assert_eq!(
                state.expire_recipients(),
                Some(server.clock.now() + Duration::from_secs(300))
            );
        }
        server.clock.advance(Duration::from_secs(299));
        assert!(
            Pinned::hold(&lease, Some(&live)).is_ok(),
            "late reconnect inside grace is valid"
        );
        // The temporary reconnect pin starts a fresh grace period on drop.
        server.clock.advance(Duration::from_secs(300));
        assert_eq!(
            Pinned::hold(&lease, Some(&live)).err().unwrap().name(),
            "RuntimeCursor"
        );
        assert!(lease.lock().unwrap().recipients.is_empty());
        server.shutdown();
    }

    #[test]
    fn expired_recipient_keeps_inflight_ack_clone_and_otherwise_reorphans_without_ack() {
        for applied in [false, true] {
            let (_tmp, server) = offline();
            let access = Access::local();
            let lease = server.view(&server.initial).unwrap();
            let observer = orphan_input(&lease, "abandoned original\nsecond line");
            let token = receiving(&server, &access, None);
            let stream = Pinned::hold(&lease, Some(&token)).unwrap();
            let mut reading = fresh();
            reading.recipient = Some(token.clone());
            let offer = read(&mut lease.lock().unwrap(), &mut reading)
                .into_iter()
                .find(|event| event["type"] == "delivery")
                .unwrap();
            let generation = offer["generation"].as_u64().unwrap();
            let receipt: Receipt =
                serde_json::from_value(offer["entries"][0]["receipt"].clone()).unwrap();
            // This is the same ownership transfer as /ack: clone under the
            // adapter lock, then perform the command outside that lock.
            let inflight = lease.lock().unwrap().recipients[&token].client.clone();
            observer.receive().unwrap();
            assert!(observer.status(true).unwrap().returned.is_empty());
            drop(stream);
            server.clock.advance(Duration::from_secs(300));
            {
                let mut state = lease.lock().unwrap();
                assert_eq!(state.expire_recipients(), None);
                assert!(state.recipients.is_empty());
            }
            assert_eq!(inflight.status(true).unwrap().returned[0].receipt, receipt);
            assert!(
                observer.status(true).unwrap().returned.is_empty(),
                "clone still owns frozen offer"
            );
            let retained = || {
                session::history(&observer.session, &cancel::Flag::new(false))
                    .unwrap()
                    .inputs
                    .get(receipt.input)
                    .is_some()
            };
            assert!(retained(), "expiry did not write Acked");
            if applied {
                inflight.acknowledge(generation).unwrap();
                inflight.acknowledge(generation).unwrap();
                assert!(
                    !retained(),
                    "an already-cloned application ACK can still finish"
                );
            }
            drop(inflight);
            if applied {
                assert!(observer.status(true).unwrap().returned.is_empty());
            } else {
                let returned = wait_returned(&observer);
                assert_eq!(returned.receipt, receipt);
                assert_eq!(returned.text, "abandoned original\nsecond line");
                assert!(retained(), "re-orphaning is not acknowledgement");
            }
            let log = records(&observer.session.join(session::LOG));
            assert_eq!(count(&log, "acked"), usize::from(applied));
            server.shutdown();
        }
    }

    #[test]
    fn background_watch_does_not_claim_or_pin_and_eviction_closes_its_owned_wait() {
        let (_tmp, server) = offline();
        let mut lease = Some(server.view(&server.initial).unwrap());
        let weak = Arc::downgrade(lease.as_ref().unwrap());
        let watch = {
            let mut view = lease.as_ref().unwrap().lock().unwrap();
            let watch = watched(&mut view);
            view.busy = true;
            watch
        };
        watching(
            &weak,
            &watch,
            Some(server.maintenance.clone()),
            |since, claim| {
                assert_eq!(since, 0);
                assert!(!claim, "a busy cache is not an SSE receiving capability");
                assert_eq!(weak.strong_count(), 2, "no worker pin across owner wait");
                drop(lease.take());
                assert_eq!(weak.strong_count(), 1);
                fill(&server);
                assert!(
                    weak.upgrade().is_none(),
                    "background work must not disable LRU eviction"
                );
                Err(Error::new("SyntheticEvictedWatch"))
            },
        );
        assert_eq!(server.views.lock().unwrap().entries.len(), VIEW_LIMIT);
        assert!(
            watch.watch(0, false).is_err(),
            "eviction explicitly closes the owned watch"
        );
        server.shutdown();
    }

    #[test]
    fn first_and_last_stream_retire_the_old_receiving_capability_wait() {
        let (_tmp, server) = offline();
        let lease = server.view(&server.initial).unwrap();
        let weak = Arc::downgrade(&lease);
        let old = watched(&mut lease.lock().unwrap());
        let first = Pinned::hold(&lease, None).unwrap();
        assert!(lease.lock().unwrap().watch.is_none());
        assert!(old.watch(0, false).is_err());
        let receiving = watched(&mut lease.lock().unwrap());
        let current = || Arc::ptr_eq(lease.lock().unwrap().watch.as_ref().unwrap(), &receiving);
        let mut second = Some(Pinned::hold(&lease, None).unwrap());
        assert!(current());
        drop(first);
        assert!(current());
        watching(
            &weak,
            &receiving,
            Some(server.maintenance.clone()),
            |_, claim| {
                assert!(
                    claim,
                    "only an actual remaining stream is a receiving capability"
                );
                drop(second.take());
                assert_eq!(lease.lock().unwrap().streams, 0);
                Err(Error::new("SyntheticLastStreamClosed"))
            },
        );
        assert!(lease.lock().unwrap().watch.is_none());
        assert!(receiving.watch(0, true).is_err());
        server.shutdown();
    }

    #[test]
    fn retired_watch_cannot_detach_its_replacement_and_shutdown_prevents_reattachment() {
        let (_tmp, server) = offline();
        let lease = server.view(&server.initial).unwrap();
        let weak = Arc::downgrade(&lease);
        let old = watched(&mut lease.lock().unwrap());
        let mut replacement = None;
        watching(&weak, &old, Some(server.maintenance.clone()), |_, claim| {
            assert!(!claim);
            let mut view = lease.lock().unwrap();
            view.unwatch();
            replacement = Some(watched(&mut view));
            Err(Error::new("SyntheticRetiredWatch"))
        });
        let replacement = replacement.unwrap();
        {
            let view = lease.lock().unwrap();
            assert!(view.client.is_some());
            assert!(Arc::ptr_eq(view.watch.as_ref().unwrap(), &replacement));
        }
        server.shutdown();
        let mut view = lease.lock().unwrap();
        assert!(view.client.is_none() && view.watch.is_none());
        assert_eq!(
            view.connected().unwrap_err().name(),
            Error::RUNTIME_DISCONNECTED
        );
        assert!(server.view(&server.initial).is_err());
        assert!(replacement.watch(0, false).is_err());
    }

    /// A quiet status of `client`'s authority retaining `warnings`, as it
    /// observes it.
    fn warned(
        client: &Client,
        seen: Option<u64>,
        warnings: Vec<(u64, String)>,
    ) -> lh_host::client::Status {
        let mut status = warning_status(client.incarnation.clone());
        (status.busy, status.seen, status.log_failed) = (None, seen, false);
        status.warnings = warnings;
        client.observe_status(&mut status);
        status
    }
    fn noticed(view: &View, reading: &mut Reading, incarnation: &str) -> Vec<(u64, String)> {
        let notices = view.notices(reading, incarnation).into_iter();
        let notice = |(_, event)| match event {
            AuthorityEvent::Notice(note) => Some((note.seq, note.text)),
            _ => None,
        };
        notices.filter_map(notice).collect()
    }
    fn warning_status(incarnation: String) -> lh_host::client::Status {
        lh_host::client::Status {
            status: None,
            incarnation,
            warming: Default::default(),
            busy: Some(3),
            seen: Some(9),
            queued: Vec::new(),
            questions: Vec::new(),
            returned: Vec::new(),
            failure: None,
            ended: None,
            warnings: vec![(11, "same warning é".into()), (12, "same warning é".into())],
            log_failed: true,
        }
    }

    #[test]
    fn deferred_watch_warnings_survive_only_the_attached_authority_discard_paths() {
        for mode in [
            "normal",
            "admission",
            "unchanged",
            "replacement",
            "client",
            "authority",
            "status",
        ] {
            let (_tmp, server) = offline();
            let lease = server.view(&server.initial).unwrap();
            let weak = Arc::downgrade(&lease);
            let watch = {
                let mut view = lease.lock().unwrap();
                let watch = watched(&mut view);
                (view.run, view.busy) = (Some(77), true);
                watch
            };
            let version = lease.lock().unwrap().changed.version();
            let mut calls = 0;
            watching(
                &weak,
                &watch,
                Some(server.maintenance.clone()),
                |since, claim| {
                    calls += 1;
                    assert!(!claim);
                    let mut view = lease.lock().unwrap();
                    if calls == 2 {
                        assert!(matches!(mode, "normal" | "admission" | "unchanged"));
                        assert_eq!(since, if mode == "normal" { 1 } else { 0 });
                        view.unwatch();
                        // The preceding Client observation consumed these warnings.
                        let mut next = warning_status(watch.incarnation.clone());
                        next.warnings.clear();
                        return Ok((2, next));
                    }
                    assert_eq!(calls, 1);
                    let mut status = warning_status(watch.incarnation.clone());
                    match mode {
                        "normal" | "unchanged" => {}
                        "admission" => view.admissions += 1,
                        "replacement" => {
                            view.unwatch();
                            view.watch = Some(Arc::new(view.client.as_ref().unwrap().watcher()));
                        }
                        "client" => {
                            let client = terminal(&view);
                            assert_eq!(client.incarnation, watch.incarnation);
                            assert!(!client.same(&watch));
                            view.unwatch();
                            view.watch = Some(Arc::new(client.watcher()));
                            view.client = Some(client);
                        }
                        "authority" => {
                            let mut client = view.client.as_ref().unwrap().clone();
                            client.incarnation = "replacement-authority".into();
                            view.unwatch();
                            view.watch = Some(Arc::new(client.watcher()));
                            view.client = Some(client);
                        }
                        "status" => status.incarnation = "foreign-answer".into(),
                        _ => unreachable!(),
                    }
                    Ok((u64::from(mode != "unchanged"), status))
                },
            );
            let view = lease.lock().unwrap();
            let retained = matches!(mode, "normal" | "admission" | "unchanged" | "replacement");
            assert_eq!(
                watch.current_run(),
                (mode == "normal").then_some(3),
                "obsolete full observation changed the Client run: {mode}"
            );
            assert_eq!(view.changed.version() > version, retained, "{mode}");
            assert_eq!(
                view.run,
                Some(if mode == "normal" { 3 } else { 77 }),
                "{mode}"
            );
            assert_eq!(
                view.log_failed,
                mode == "normal",
                "obsolete control was adopted: {mode}"
            );
            assert!(
                view.client.is_some(),
                "a retired reply must not detach its successor"
            );
            let mut reading = Reading::new(Cursor::default());
            let notices = noticed(&view, &mut reading, &watch.incarnation);
            let expected: Vec<(u64, String)> = if retained {
                vec![(11, "same warning é".into()), (12, "same warning é".into())]
            } else {
                Vec::new()
            };
            assert_eq!(view.warnings, expected, "{mode}");
            assert_eq!(
                notices, expected,
                "distinct identical-text sequences must both publish"
            );
            assert!(
                view.notices(&mut reading, &watch.incarnation).is_empty(),
                "publish once"
            );
            drop(view);
            server.shutdown();
        }
    }

    #[test]
    fn deferred_warning_11_then_foreground_11_and_12_publish_once_without_stale_control() {
        let (_tmp, server) = offline();
        let lease = server.view(&server.initial).unwrap();
        let weak = Arc::downgrade(&lease);
        let watch = watched(&mut lease.lock().unwrap());
        let notices =
            |view: &View, reading: &mut Reading| noticed(view, reading, &watch.incarnation);
        let expected = vec![
            (11, "retained upstream 11 é".to_owned()),
            (12, "newer upstream 12 é".to_owned()),
        ];
        let returned = |sequence| lh_core::authority::Returned {
            receipt: lh_core::authority::Receipt {
                input: 1,
                client: "0123456789abcdef".into(),
                id: 1,
            },
            text: "private returned input".into(),
            fenced: true,
            sequence,
        };
        let mut advanced = Reading::new(Cursor::default());
        let mut calls = 0;
        watching(
            &weak,
            &watch,
            Some(server.maintenance.clone()),
            |since, claim| {
                calls += 1;
                assert!(!claim);
                let mut view = lease.lock().unwrap();
                if calls == 1 {
                    // watch_deferred decoded 11, without advancing Client cursors.
                    let mut older = warning_status(watch.incarnation.clone());
                    older.warnings = vec![expected[0].clone()];
                    older.busy = Some(999);
                    older.returned = vec![returned(89)];
                    older.log_failed = false;

                    // The foreground wins the View lock. Native retention still
                    // includes 11, because only this observation consumes it.
                    let mut newer = warning_status(watch.incarnation.clone());
                    newer.warnings = expected.clone();
                    newer.returned = vec![returned(91)];
                    view.client.as_ref().unwrap().observe_status(&mut newer);
                    view.apply(Ok(newer));
                    assert_eq!(notices(&view, &mut advanced), expected);
                    assert_eq!(watch.current_run(), Some(3));
                    view.admissions += 1;
                    return Ok((1, older));
                }
                assert_eq!(calls, 2);
                assert_eq!(since, 0, "obsolete admission must restart the owner watch");
                assert_eq!(view.run, Some(3), "do not apply 11's stale control");
                assert!(view.log_failed);
                assert_eq!(watch.current_run(), Some(3), "stale run was observed");
                assert_eq!(
                    watch.acknowledge(89).unwrap_err().name(),
                    "RuntimeCursor",
                    "stale returned generation must fail before any ACK I/O"
                );
                assert_eq!(view.returned.keys().copied().collect::<Vec<_>>(), [91]);
                let mut fresh = Reading::new(Cursor::default());
                assert_eq!(notices(&view, &mut fresh), expected);
                assert!(notices(&view, &mut advanced).is_empty());
                assert!(
                    notices(&view, &mut fresh).is_empty(),
                    "fresh reader replayed"
                );
                assert!(
                    notices(&view, &mut advanced).is_empty(),
                    "advanced reader replayed"
                );
                view.unwatch();
                // Even a repeated raw batch is filtered only by the Client.
                let mut next = warning_status(watch.incarnation.clone());
                next.warnings = expected.clone();
                Ok((2, next))
            },
        );
        assert_eq!(calls, 2);
        assert_eq!(lease.lock().unwrap().warnings, expected);
        server.shutdown();
    }

    #[test]
    fn same_incarnation_cache_recreation_preserves_warning_257_and_suppresses_replay() {
        const OLD: &str = "retained warning é";
        const NEW: &str = "fresh warning 257 é";
        // Seed the browser from a snapshot the fixture's log fits whole.
        let seed = |view: &mut View, client: &Client, browser: &mut lh_front::View, reset| {
            let mut reading = Reading::new(Cursor::default());
            let incarnation = &client.incarnation;
            let snapshot = view.snapshot(&mut reading, incarnation, reset).unwrap();
            let rest = view.materialize(&mut reading, incarnation).unwrap();
            for (_, event) in snapshot.into_iter().chain(rest) {
                browser.apply(event);
            }
            assert!(reading.seed.is_none(), "fixture fits one materialization");
            reading
        };
        for reset in [false, true] {
            let (_tmp, server) = offline();
            let lease = server.view(&server.initial).unwrap();
            let weak = Arc::downgrade(&lease);
            let mut browser = browser(80, 24);
            let keeper = {
                let mut view = lease.lock().unwrap();
                view.connected().unwrap();
                let client = view.client.as_ref().unwrap().clone();
                let mut reading = seed(&mut view, &client, &mut browser, false);
                let old = (1..=WARNING_COUNT as u64).map(|seq| (seq, OLD.into()));
                let status = warned(&client, view.seen, old.collect());
                view.apply(Ok(status));
                for (_, event) in view.notices(&mut reading, &client.incarnation) {
                    browser.apply(event);
                }
                browser.apply(view.status());
                browser.apply(view.status());
                assert_eq!(shown(&browser, OLD), WARNING_COUNT);
                assert_eq!(shown(&browser, NEW), 0);
                client
            };

            // Keep the native authority alive, not the HTTP/cache adapter.
            drop(lease);
            fill(&server);
            assert!(weak.upgrade().is_none(), "the old adapter was evicted");
            let recreated = server.view(&server.initial).unwrap();
            {
                let mut view = recreated.lock().unwrap();
                view.connected().unwrap();
                let client = view.client.as_ref().unwrap().clone();
                assert!(!client.same(&keeper), "this must be a new native view");
                assert_eq!(client.incarnation, keeper.incarnation);
                assert!(view.warnings.is_empty());

                // Model the native latest-256 retention after warning 257.
                // The new Client must consume the real upstream IDs, not
                // restart an HTTP-local publication counter at one.
                let text = |seq| if seq == 257 { NEW } else { OLD }.to_owned();
                let retained = (2..=WARNING_COUNT as u64 + 1).map(|seq| (seq, text(seq)));
                let status = warned(&client, view.seen, retained.collect());
                view.apply(Ok(status));
                assert_eq!(view.warnings.len(), WARNING_COUNT);
                assert_eq!(view.warnings.first().unwrap().0, 2);
                assert_eq!(view.warnings.last().unwrap().0, 257);
                seed(&mut view, &client, &mut browser, reset);
                for _ in 0..2 {
                    // A new stream can replay Notices; Status repeats them too.
                    let mut replay = Reading::new(Cursor::default());
                    for (_, event) in view.notices(&mut replay, &client.incarnation) {
                        browser.apply(event);
                    }
                    browser.apply(view.status());
                }
                assert_eq!(shown(&browser, NEW), 1, "fresh warning lost or repeated");
                assert_eq!(shown(&browser, OLD), 0, "old warnings replayed: {reset}");
            }
            drop(keeper);
            server.shutdown();
        }
    }

    #[test]
    fn warning_reconnects_fence_incarnations_without_resetting_same_authority_dedupe() {
        const OLD: &str = "old authority warning é";
        const NEW: &str = "newly retained warning é";
        let fold = |view: &mut View, reading: &mut Reading, browser: &mut lh_front::View| {
            let mut events = Vec::new();
            for bytes in view.frames(reading).unwrap() {
                let text = std::str::from_utf8(&bytes).unwrap();
                for data in text.lines().filter_map(|line| line.strip_prefix("data: ")) {
                    let event: AuthorityEvent = serde_json::from_str(data).unwrap();
                    browser.apply(event.clone());
                    events.push(event);
                }
            }
            assert!(reading.seed.is_none(), "fixture fits one materialization");
            events
        };
        let notices = |events: &[AuthorityEvent]| -> Vec<u64> {
            events
                .iter()
                .filter_map(|event| match event {
                    AuthorityEvent::Notice(note) if note.level == lh_core::Level::Warning => {
                        Some(note.seq)
                    }
                    _ => None,
                })
                .collect()
        };
        for mode in ["same", "changed", "snapshot", "reset"] {
            let tmp = tempdir();
            let mut view = offline_view(tmp.path());
            view.connected().unwrap();
            // Model authority IDs on fresh attachments to the fixture's
            // unchanged log, without restarting a process or waiting on time.
            let a = "A".repeat(43);
            let b = "B".repeat(43);
            view.client.as_mut().unwrap().incarnation = a.clone();
            let keeper = view.client.as_ref().unwrap().clone();
            let end = Some(keeper.facts().settled().unwrap().end);
            view.apply(Ok(warned(&keeper, end, vec![(900, OLD.into())])));
            let mut reading = Reading::new(Cursor::default());
            let mut browser = browser(80, 24);
            assert_eq!(notices(&fold(&mut view, &mut reading, &mut browser)), [900]);
            assert_eq!(reading.warned, 900);
            assert_eq!(reading.cursor.incarnation, a);
            assert_eq!(shown(&browser, OLD), 1);

            // Idle/shutdown/name teardown and transport loss share detach.
            if mode == "same" {
                view.detach();
            } else {
                view.apply(Err(Error::new("SyntheticDisconnected")));
            }
            assert!(view.client.is_none() && view.status.is_none());
            assert!(
                view.warnings.is_empty(),
                "retired warnings are not relabeled"
            );
            assert_eq!(reading.warned, 900, "detachment does not reset a reader");
            view.connected().unwrap();
            let incarnation = if mode == "same" { &a } else { &b };
            view.client.as_mut().unwrap().incarnation = incarnation.clone();
            let client = view.client.as_ref().unwrap().clone();
            assert!(!client.same(&keeper), "reattach uses fresh Client cursors");
            let sequence = if mode == "same" { 901 } else { 1 };
            let mut warnings = vec![(sequence, NEW.into())];
            if mode == "same" {
                warnings.insert(0, (900, OLD.into()));
            }
            let end = Some(client.facts().settled().unwrap().end);
            view.apply(Ok(warned(&client, end, warnings)));
            assert_eq!(view.warnings.last().unwrap().0, sequence);

            if matches!(mode, "snapshot" | "reset") {
                let reset = mode == "reset";
                if !reset {
                    // Exercise the descriptor path before it overwrites the
                    // retained cursor's old incarnation and warning progress.
                    reading.started = false;
                }
                for (_, event) in view.snapshot(&mut reading, incarnation, reset).unwrap() {
                    browser.apply(event);
                }
                assert_eq!(reading.warned, if reset { 1 } else { 0 });
            }
            let events = fold(&mut view, &mut reading, &mut browser);
            assert_eq!(reading.cursor.incarnation, *incarnation);
            assert_eq!(reading.warned, sequence);
            assert_eq!(
                notices(&events),
                if mode == "reset" {
                    Vec::new()
                } else {
                    vec![sequence]
                },
                "reset snapshots retain Notice suppression; Status carries warning 1"
            );
            if matches!(mode, "same" | "changed") {
                assert!(
                    events.iter().all(|event| !matches!(
                        event,
                        AuthorityEvent::Snapshot(_) | AuthorityEvent::Reset { .. }
                    )),
                    "a reconnect must not reset the portable document"
                );
            }
            if mode != "same" {
                for event in &events {
                    match event {
                        AuthorityEvent::Notice(note) => assert_ne!(note.text, OLD),
                        AuthorityEvent::Status { warnings, .. } => {
                            assert!(warnings.iter().all(|note| note.text != OLD));
                        }
                        _ => {}
                    }
                }
            }
            let old_count = usize::from(!matches!(mode, "snapshot" | "reset"));
            assert_eq!(shown(&browser, OLD), old_count, "old replayed: {mode}");
            assert_eq!(shown(&browser, NEW), 1, "fresh lost or repeated: {mode}");
            assert!(notices(&fold(&mut view, &mut reading, &mut browser)).is_empty());
            // Another stream replays native retained IDs. The same portable
            // View keeps its authority's high-water mark, without a reset.
            let mut replay = Reading::new(Cursor::default());
            for (_, event) in view.notices(&mut replay, incarnation) {
                browser.apply(event);
            }
            browser.apply(view.status());
            assert_eq!(shown(&browser, OLD), old_count, "retained replayed: {mode}");
            assert_eq!(shown(&browser, NEW), 1, "duplicate escaped dedupe: {mode}");

            view.detach();
            drop(keeper);
        }
    }

    #[test]
    fn retained_warnings_are_bounded_and_drained_before_normal_apply() {
        let tmp = tempdir();
        let mut view = offline_view(tmp.path());
        let mut status = warning_status("literal-authority".into());
        status.warnings = vec![(11, "same".into()), (12, "same".into())];
        assert!(view.retain_warnings(&mut status.warnings));
        assert!(status.warnings.is_empty());
        view.apply(Ok(status));
        assert_eq!(
            view.warnings,
            vec![(11, "same".to_owned()), (12, "same".to_owned())]
        );
        let mut drained = Vec::new();
        assert!(!view.retain_warnings(&mut drained));
        let mut many = (13..=WARNING_COUNT as u64 + 12)
            .map(|seq| (seq, "same".into()))
            .collect();
        view.retain_warnings(&mut many);
        assert_eq!(view.warnings.len(), WARNING_COUNT);
        assert_eq!(view.warnings.first().unwrap().0, 13);
        assert_eq!(view.warnings.last().unwrap().0, WARNING_COUNT as u64 + 12);
    }

    #[test]
    fn direct_prompt_without_a_stream_finishes_and_detaches_on_owner_push() {
        let tmp = tempdir();
        let (arrived, request) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let peer = Peer::serve(1, move |_, stream| {
            arrived.send(()).unwrap();
            released.recv_timeout(HANG).unwrap();
            stream.write_all(&finished()).unwrap();
        });
        let server = entry(tmp.path(), &peer.url);
        let token = receiving(&server, &Access::local(), None);
        server.clock.advance(Duration::from_secs(300));
        let lease = server.view(&server.initial).unwrap();
        let run = {
            let mut view = lease.lock().unwrap();
            admitted(&mut view, "direct, no SSE").run
        };
        request.recv_timeout(HANG).unwrap();
        let stop = cancel::Flag::new(false);
        struct Stop<'a>(&'a cancel::Flag);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let background = AtomicBool::new(false);
        let finished = AtomicBool::new(false);
        let (watching, watched) = mpsc::channel();
        let (detached, completed) = mpsc::channel();
        let tick = || {
            let due = server.tick();
            let views = server.views.lock().unwrap();
            let state = views.entries[&server.initial].0.lock().unwrap();
            assert_eq!(state.streams, 0);
            if state.busy && state.watch.is_some() && !background.swap(true, Ordering::SeqCst) {
                assert!(!state.recipients.contains_key(&token));
                assert!(
                    session::locked(&server.initial_path),
                    "expiry cannot cancel accepted work"
                );
                watching.send(()).unwrap();
            }
            if !state.busy
                && state.client.is_none()
                && background.load(Ordering::SeqCst)
                && !finished.swap(true, Ordering::SeqCst)
            {
                assert!(state.watch.is_none());
                assert_eq!(state.failure.as_ref().map(|done| done.run), Some(run));
                detached.send(()).unwrap();
                stop.store(true, Ordering::Release);
            }
            due
        };
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        thread::scope(|scope| {
            let _stop = Stop(&stop);
            let worker = scope.spawn(|| {
                http::listen(
                    listener.into(),
                    &stop,
                    Arc::new(|_, _| panic!("no HTTP peers")),
                    Arc::new(|_| Ok(())),
                    &server.maintenance,
                    &tick,
                )
            });
            watched.recv_timeout(HANG).unwrap();
            drop(lease);
            release.send(()).unwrap();
            completed.recv_timeout(HANG).unwrap();
            worker.join().unwrap().unwrap();
        });
        let log = records(&server.initial_path.join(session::LOG));
        assert_eq!(count(&log, "done"), 1);
        assert_eq!(done_of(&log)["outcome"], "completed");
        assert!(done_of(&log)["error"].is_null());
        assert!(has(
            &log,
            json!({"type": "message", "message": {"content": "finished"}})
        ));
        assert_eq!(peer.finish().len(), 1);
        server.shutdown();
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
    /// Fixture-only owner observation, not another public HTTP endpoint.
    fn view_state(shared: &SharedView) -> Value {
        let mut view = shared.lock().unwrap();
        let target = observed(&mut view);
        json!({"current":view.id(), "name":view.name, "incarnation":target.incarnation, "run":target.run, "seen":target.seen})
    }
    fn start_view(view: &mut View, task: Task) {
        let target = observed(view);
        view.admit(task, &target, true).unwrap();
    }
    fn wait_question(view: &SharedView) -> Value {
        let mut asked = Value::Null;
        wait_for("no shared approval", || {
            let mut view = view.lock().unwrap();
            view.applied();
            let Some(question) = view.pending.values().next() else {
                return false;
            };
            let incarnation = &view.client.as_ref().unwrap().incarnation;
            asked = json!({"incarnation": incarnation, "run": question.run, "id": question.id});
            true
        });
        asked
    }
    fn wait_idle(view: &SharedView) {
        wait_for("browser work did not finish", || {
            let mut state = view.lock().unwrap();
            state.applied();
            !state.busy
        });
    }
    fn wait_stopped(client: &Client) {
        wait_for("the run did not stop", || {
            client.status(true).unwrap().busy.is_none()
        });
    }
    fn completed(client: &Client, run: u64) {
        let outcome = wait_finished(client, run).outcome;
        assert_eq!(outcome, Some(lh_core::record::Outcome::Completed));
    }
    fn admitted(view: &mut View, text: &str) -> lh_host::client::Admission {
        let target = observed(view);
        view.admit(Task::Prompt(text.into()), &target, false)
            .unwrap()
    }
    fn wait_finished(client: &Client, run: u64) -> lh_core::authority::Failure {
        let mut done = None;
        wait_for(&format!("run {run} did not finish"), || {
            done = client
                .status(true)
                .unwrap()
                .failure
                .filter(|done| done.run == run);
            done.is_some()
        });
        done.unwrap()
    }
    fn wait_returned(client: &Client) -> Returned {
        client.receive().unwrap();
        let mut returned = Vec::new();
        wait_for("detached input was not re-orphaned", || {
            returned = client.status(true).unwrap().returned;
            !returned.is_empty()
        });
        assert_eq!(returned.len(), 1);
        returned.remove(0)
    }
    fn read(state: &mut View, reading: &mut Reading) -> Vec<Value> {
        state
            .frames(reading)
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
    fn fresh() -> Reading {
        Reading::new(Cursor::default())
    }
    /// A browser that holds the view open: a live recipient the listener does
    /// not detach.
    fn watch(view: &SharedView) -> Pinned {
        Pinned::hold(view, None).unwrap()
    }
    /// The settings two views of one session record are taken from the log.
    fn current(state: &mut View) -> Vec<Value> {
        state.connected().unwrap();
        catch_up(state)
    }
    /// Everything a browser that just opened the stream reads, writing each
    /// batch as a real one does.
    fn catch_up(state: &mut View) -> Vec<Value> {
        drain(state, &mut fresh())
            .iter()
            .flat_map(legacy())
            .collect()
    }
    /// The events `reading` reads, as sent, until the server has nothing
    /// more to say.
    fn drain(state: &mut View, reading: &mut Reading) -> Vec<Value> {
        let mut out = Vec::new();
        loop {
            let batch = read(state, reading);
            if batch.is_empty() {
                return out;
            }
            out.extend(batch);
        }
    }
    /// A leftover accepted input whose origin is gone: the log holds it and
    /// no view has claimed it. The passive browser stays attached but has no
    /// receiving SSE stream.
    fn orphan_input(view: &SharedView, text: &str) -> Client {
        let mut state = view.lock().unwrap();
        let mut log = begun(&state.path, &state.cfg);
        log.append(Record::Settings(state.settings())).unwrap();
        let input = log.history.inputs.next().unwrap();
        log.append(Record::Accepted {
            input,
            client: "0123456789abcdef".into(),
            id: 1,
            text: text.into(),
            at_ms: 0,
            origin: lh_core::record::InputOrigin::View,
        })
        .unwrap();
        drop(log);
        state.connected().unwrap();
        terminal(&state)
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
        let (tmp, server) = offline();
        let access = Access::local();
        let key = capability(&access);
        let other = local::Capability::new().unwrap();
        let used = server.views.lock().unwrap().used;
        let mut routes = session_routes(&server.initial, "tool-1.bin");
        routes.drain(..2);
        routes.extend([
            ("GET", format!("/s/{}/view", server.initial)),
            ("GET", "/s/nonexistent/sessions".to_owned()),
            ("POST", "/s/nonexistent/prompt".to_owned()),
            ("GET", "/future-route".to_owned()),
            ("POST", "/".to_owned()),
            ("POST", format!("/s/{}/", server.initial)),
        ]);
        for (method, path) in routes {
            for (headers, query) in [
                (vec![], false),
                (vec!["Bearer wrong".into()], false),
                (vec![other.header()], false),
                (vec![key.clone(), key.clone()], false),
                (vec![key.clone(), "Bearer wrong".into()], false),
                (vec![], true),
            ] {
                let target = match query {
                    true => format!("{path}?cap={}", key.strip_prefix("Bearer ").unwrap()),
                    false => path.clone(),
                };
                let request = local_request(method, &target, headers);
                assert_eq!(
                    authorize(&access, &request).unwrap_err().name(),
                    "Unauthorized"
                );
                let (status, body, _) = exchange_request(&server, &access, request);
                assert_eq!(status, 401, "{method} {path}");
                assert_eq!(body, br#"{"error":"Unauthorized"}"#);
                assert_eq!(server.views.lock().unwrap().used, used);
                assert_eq!(server.views.lock().unwrap().entries.len(), 1);
                unattached(&server);
                inert(tmp.path());
            }
        }
        let ui = format!("/s/{}/ui", server.initial);
        assert_eq!(send(&server, "GET", &ui, None).0, 200);
    }
    /// Every route a session page reaches, with `artifact`.
    fn session_routes(id: &str, artifact: &str) -> Vec<(&'static str, String)> {
        let mut routes = vec![("GET", "/".into()), ("GET", page(id))];
        routes.push(("GET", "/commands".into()));
        let actions = [
            ("GET", "sessions"),
            ("GET", "view"),
            ("GET", &format!("artifact/{artifact}")),
            ("POST", "prompt"),
            ("POST", "answer"),
            ("POST", "cancel"),
            ("POST", "receive"),
            ("POST", "ack"),
            ("POST", "send-now"),
            ("GET", "ui"),
        ];
        routes.extend(actions.map(|(method, action)| (method, format!("/s/{id}/{action}"))));
        routes
    }
    /// No cached view holds a runtime attachment.
    fn unattached(server: &Serve) {
        let views = server.views.lock().unwrap();
        let mut entries = views.entries.values();
        assert!(entries.all(|(view, _)| view.lock().unwrap().client.is_none()));
    }
    /// A local request as a proxy at `access` sends it, when it is one.
    fn proxied(access: &Access, mut request: http::Request) -> http::Request {
        if let Access::Proxy { host, origin } = access {
            request.headers[0].1 = host.clone();
            request.headers[1].1 = origin.clone();
        }
        request
    }

    #[test]
    fn public_shells_are_identical_for_real_and_invented_ids_without_cache_admission() {
        let (tmp, server) = offline();
        for access in [
            Access::local(),
            Access::proxy("https://phone.example").unwrap(),
        ] {
            let used = server.views.lock().unwrap().used;
            let mut bodies = Vec::new();
            let shells = [
                page(&server.initial),
                "/s/nonexistent/".into(),
                "/s/parent/child/".into(),
            ];
            for path in shells {
                let request = proxied(&access, local_request("GET", &path, vec![]));
                let (status, body, head) = exchange_request(&server, &access, request);
                assert_eq!(status, 200);
                assert!(head.contains("cache-control: no-store"));
                assert!(head.contains("referrer-policy: no-referrer"));
                // The page names no session and runs no inline script: every
                // id gets one shell, admitted by `'self'` alone.
                assert!(head.contains("script-src 'self'"));
                assert!(!head.contains("script-src 'sha256-"));
                assert!(head.contains("frame-ancestors 'none'"));
                assert!(head.contains("worker-src 'none'"));
                assert!(head.contains("x-content-type-options: nosniff"));
                bodies.push(body);
            }
            assert!(bodies.windows(2).all(|pair| pair[0] == pair[1]));
            assert_eq!(server.views.lock().unwrap().used, used);
            // `/` is the capability hop, never a session page and never an
            // inline script: it names one session and loads `/boot.mjs`.
            let request = proxied(&access, local_request("GET", "/", vec![]));
            let (status, root, head) = exchange_request(&server, &access, request);
            assert_eq!(status, 200, "{head} {:?}", String::from_utf8_lossy(&root));
            assert!(head.contains("script-src 'self'"), "{head}");
            assert!(!head.contains("script-src 'sha256-"), "{head}");
            assert_ne!(root, bodies[0], "the hop is not a session page");
            let root = String::from_utf8_lossy(&root);
            assert!(root.contains("/boot.mjs"), "{root}");
            let named = format!("name=\"lh-session\" content=\"{}\"", server.initial);
            assert!(root.contains(&named), "{root}");
        }
        unattached(&server);
        assert!(!runtime(tmp.path()));
    }

    #[test]
    fn prepared_local_endpoint_uses_actual_port_and_cleans_up_when_not_run() {
        use std::os::unix::fs::MetadataExt;
        let tmp = tempdir();
        let endpoint = Local::bind(tmp.path(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let address = endpoint.bound.ipv4.local_addr().unwrap();
        assert_ne!(address.port(), 0);
        // The endpoint holds its port: another bind is refused.
        let taken = TcpListener::bind(address).unwrap_err();
        assert_eq!(taken.raw_os_error(), Some(libc::EADDRINUSE));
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
        // Dropped, it listens no more. Binding the port again would race any
        // test that binds port 0 meanwhile; a connection asks the port itself.
        let refused = std::net::TcpStream::connect(address).unwrap_err();
        assert!(
            matches!(
                refused.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::ConnectionReset
            ),
            "{refused}"
        );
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
        // The IPv4 half it bound first is closed again: nothing listens there.
        let refused = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::ConnectionRefused);
    }

    #[test]
    fn restart_rotates_origin_and_all_routes_reject_old_or_alias_authorities() {
        let tmp = tempdir();
        // A restart binds a port of its own: binding the released one again
        // would race any test that binds port 0 meanwhile. The name is what
        // rotates, whatever the port.
        let name = |host: &str| {
            let host = host.strip_prefix("lh-").unwrap();
            host.split_once(".localhost:").unwrap().0.to_owned()
        };
        let previous = Local::bind(tmp.path(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let old_name = name(&previous.host);
        let old_key = previous.capability.header();
        drop(previous);
        let current = Local::bind(tmp.path(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let port = current.bound.ipv4.local_addr().unwrap().port();
        let old_host = format!("lh-{old_name}.localhost:{port}");
        let name = name(&current.host);
        assert_ne!(name, old_name);
        assert!(!current.capability.accepts(Some(&old_key)));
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
        for (method, path) in session_routes(&server.initial, "tool-0.bin") {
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
        assert!(!runtime(tmp.path()));
    }

    #[test]
    fn navigation_is_page_local_and_fresh_ids_are_reserved_without_runtime_attachments() {
        let (tmp, server) = offline();
        let first = server.initial.clone();
        let first_view = server.view(&first).unwrap();
        let new = json!({"text": "/new second"});
        let (status, answer) = send(&server, "POST", &format!("/s/{first}/prompt"), Some(new));
        assert_eq!(status, 200);
        let destination = answer["navigate"].as_str().unwrap();
        let (second, action) = selected(destination).unwrap();
        assert_eq!(action, "");
        assert_ne!(first, second);
        assert_eq!(first_view.lock().unwrap().id(), first);
        let second_view = server.view(second).unwrap();
        assert_eq!(second_view.lock().unwrap().name.as_deref(), Some("second"));
        unattached(&server);
        inert(tmp.path());
        let back = json!({"text": format!("/session {first}")});
        let (_, back) = send(&server, "POST", &format!("/s/{second}/prompt"), Some(back));
        assert_eq!(back["navigate"], page(&first));
        assert_eq!(second_view.lock().unwrap().id(), second);
        let (status, body) = send(&server, "GET", "/", None);
        assert_eq!(status, 200);
        assert_eq!(body["navigate"], page(&first));
        assert_eq!(send(&server, "GET", "/sessions", None).0, 404);
    }

    #[test]
    fn cache_bounds_reservations_and_returns_503_when_every_view_is_pinned() {
        let (tmp, server) = offline();
        let mut pinned = vec![server.view(&server.initial).unwrap()];
        for _ in 1..VIEW_LIMIT {
            let id = server.reserve(None, None).unwrap();
            pinned.push(server.view(&id).unwrap());
        }
        assert_eq!(server.views.lock().unwrap().entries.len(), VIEW_LIMIT);
        let new = Some(json!({"text": "/new refused"}));
        let (status, body) = send(
            &server,
            "POST",
            &format!("/s/{}/prompt", server.initial),
            new,
        );
        assert_eq!(status, 503);
        assert_eq!(body["error"], "ViewLimit");
        pinned.pop();
        fill(&server);
        fill(&server);
        assert_eq!(server.views.lock().unwrap().entries.len(), VIEW_LIMIT);
        inert(tmp.path());
    }

    #[test]
    fn session_locks_are_independent_and_arbitrary_urls_cannot_create_sessions() {
        let (tmp, server) = offline();
        let first = server.view(&server.initial).unwrap();
        let second = server.reserve(None, None).unwrap();
        let _held = first.lock().unwrap();
        assert!(server.views.try_lock().is_ok());
        let help = Some(json!({"text": "/help"}));
        assert_eq!(
            send(&server, "POST", &format!("/s/{second}/prompt"), help).0,
            200
        );
        assert_eq!(send(&server, "GET", "/s/unreserved/", None).0, 200);
        for path in [
            "/s/../",
            "/s/%2e%2e/",
            "/s/one//two/",
            "/s/.hidden/",
            "/s/name%2fchild/view",
        ] {
            assert_eq!(send(&server, "GET", path, None).0, 400, "{path}");
        }

        assert!(!tmp.path().join("sessions/unreserved").exists());
        assert_eq!(
            selected("/s/parent/child/view").unwrap(),
            ("parent/child", "view")
        );
        assert_eq!(
            selected("/s/parent/child/artifact/tool-0.bin").unwrap(),
            ("parent/child", "artifact/tool-0.bin")
        );
    }

    #[test]
    fn evicting_an_adapter_preserves_work_and_reopening_rereads_the_session() {
        let (tmp, peer, server) = entered(vec![asks("pending", "touch never"), finished()]);
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        start_view(
            &mut view.lock().unwrap(),
            Task::Prompt("survive eviction".into()),
        );
        let question = wait_question(&view);
        let path = view.lock().unwrap().path.clone();
        drop(view);
        fill(&server);
        assert!(!server.views.lock().unwrap().entries.contains_key(&id));
        assert!(session::locked(&path), "eviction cancelled accepted work");
        let reopened = server.view(&id).unwrap();
        {
            let mut view = reopened.lock().unwrap();
            view.connected().unwrap();
            view.applied();
            assert_eq!(view.pending.len(), 1);
            let events = catch_up(&mut view);
            assert_eq!(asked(&events), ["survive eviction"]);
            assert!(
                count(&events, "approval") > 0,
                "a view that joined late is not told what waits: {events:?}"
            );
        }
        let deny = Some(answer(&question, "deny"));
        assert_eq!(
            send(&server, "POST", &format!("/s/{id}/answer"), deny).1["ok"],
            true
        );
        wait_idle(&reopened);
        assert!(!tmp.path().join("never").exists());
        assert_eq!(
            records(&path.join("conversation.jsonl")).last().unwrap()["outcome"],
            "completed"
        );
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn cross_session_answer_and_cancel_targets_are_never_retargeted() {
        let (tmp, peer, server) = entered(vec![
            asks("first", "touch never-first"),
            asks("second", "touch never-second"),
        ]);
        let first = server.view(&server.initial).unwrap();
        start_view(&mut first.lock().unwrap(), Task::Prompt("first".into()));
        let target = wait_question(&first);
        let second_id = server.reserve(None, None).unwrap();
        let second = server.view(&second_id).unwrap();
        start_view(&mut second.lock().unwrap(), Task::Prompt("second".into()));
        let second_target = wait_question(&second);
        assert_ne!(target["run"], second_target["run"]);
        let ok = |action: &str, id: &str, body: Value| {
            send(&server, "POST", &format!("/s/{id}/{action}"), Some(body)).1["ok"].clone()
        };
        assert_eq!(ok("answer", &second_id, answer(&target, "allow")), false);
        assert_eq!(ok("cancel", &second_id, run_of(&target)), false);
        assert_eq!(second.lock().unwrap().run, second_target["run"].as_u64());
        for (id, target) in [(&server.initial, target), (&second_id, second_target)] {
            assert_eq!(ok("cancel", id, run_of(&target)), true);
        }
        wait_idle(&first);
        wait_idle(&second);
        assert!(!tmp.path().join("never-first").exists());
        assert!(!tmp.path().join("never-second").exists());
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn escaped_http_prompts_keep_the_decoded_limit_independent() {
        let aliases = Aliases::new(&Default::default()).unwrap();
        for text in [
            "\"".repeat(200_000),
            "\u{0001}".repeat(PROMPT_LIMIT),
            "\u{0001}".repeat(PROMPT_LIMIT + 1),
        ] {
            let encoded = serde_json::to_vec(&json!({
                "text": text,
                "target": {"incarnation": "literal", "run": null, "seen": 19}
            }))
            .unwrap();
            assert!(encoded.len() <= http::BODY_LIMIT);
            let request = http::Request {
                method: "POST".into(),
                target: "/s/literal/prompt".into(),
                headers: Vec::new(),
                body: encoded,
            };
            let asked: Asked = body(&request).unwrap();
            assert_eq!(asked.text, text);
            if text.len() > PROMPT_LIMIT {
                assert_eq!(asked.command(&aliases).unwrap_err().name(), "InvalidPrompt");
            } else {
                assert!(asked.command(&aliases).unwrap().is_none());
            }
        }
    }

    #[test]
    fn a_delayed_browser_prompt_cannot_join_a_successor_run() {
        let (tmp, peer, server) = entered(vec![
            asks("first", "touch never-first"),
            asks("second", "touch never-second"),
        ]);
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        start_view(&mut view.lock().unwrap(), Task::Prompt("first".into()));
        let first = wait_question(&view);
        let stale = run_of(&first);
        let cancel = Some(stale.clone());
        assert_eq!(
            send(&server, "POST", &format!("/s/{id}/cancel"), cancel).1["ok"],
            true
        );
        wait_idle(&view);
        let terminal = terminal(&view.lock().unwrap());
        let second = begin(&terminal, Task::Prompt("successor".into()), None).unwrap();
        let question = wait_question(&view);
        assert_ne!(second.run, first["run"].as_u64().unwrap());
        assert_eq!(question["run"], second.run);
        let mut target = stale;
        target["seen"] = json!(0);
        let late = json!({"text": "late browser input", "target": target});
        let (status, failure) = send(&server, "POST", &format!("/s/{id}/prompt"), Some(late));
        assert_eq!(status, 409);
        assert_eq!(failure["error"], "RuntimeChanged");
        let update = terminal.status(true).unwrap();
        assert_eq!(update.busy, Some(second.run));
        assert_eq!(update.questions.len(), 1);
        assert_eq!(terminal.stop(second.run).unwrap(), Stop::Stopped);
        wait_stopped(&terminal);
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
        let (tmp, peer, server) = entered(vec![asks("busy", "touch never")]);
        let id = server.initial.clone();
        let idle = view_state(&server.view(&id).unwrap());
        assert!(idle["incarnation"].is_string());
        assert!(idle["run"].is_null());
        let view = server.view(&id).unwrap();
        let terminal = terminal(&view.lock().unwrap());
        let task = Task::Prompt("someone else's work".into());
        let active = begin(&terminal, task, Some(0)).unwrap();
        wait_question(&view);
        let prompt = format!("/s/{id}/prompt");
        for (incarnation, error, text) in [
            (
                idle["incarnation"].clone(),
                Some("RuntimeChanged"),
                "observed idle",
            ),
            (
                json!("previous-runtime"),
                Some("RuntimeIncarnation"),
                "observed idle",
            ),
            (idle["incarnation"].clone(), None, "/compact"),
        ] {
            let mut stale = target(&idle);
            stale["incarnation"] = incarnation;
            let body = json!({"text": text, "target": stale});
            let (status, failure) = send(&server, "POST", &prompt, Some(body));
            assert_eq!(status, 409);
            if let Some(error) = error {
                assert_eq!(failure["error"], error);
            }
        }
        assert_eq!(terminal.status(true).unwrap().busy, Some(active.run));
        assert_eq!(terminal.stop(active.run).unwrap(), Stop::Stopped);
        wait_stopped(&terminal);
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
        let (_tmp, peer, server) = entered(vec![finished()]);
        let id = server.initial.clone();
        let idle = view_state(&server.view(&id).unwrap());
        assert!(idle["run"].is_null());
        assert_eq!(idle["seen"], 0);
        let stale = target(&idle);
        let view = server.view(&id).unwrap();
        let terminal = terminal(&view.lock().unwrap());
        let task = Task::Prompt("another view's complete turn".into());
        let other = begin(&terminal, task, Some(0)).unwrap();
        completed(&terminal, other.run);
        wait_idle(&view);
        for edited in [false, true] {
            let path = view.lock().unwrap().path.clone();
            if edited {
                terminal
                    .edit(
                        &terminal.facts().settled().unwrap(),
                        Some(vec![
                            lh_host::client::EditEntry::Keep(0),
                            lh_host::client::EditEntry::Keep(1),
                        ]),
                        None,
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
            let current = view_state(&server.view(&id).unwrap());
            assert_eq!(current["incarnation"], idle["incarnation"]);
            assert!(current["run"].is_null());
            assert!(current["seen"].as_u64().unwrap() > 0);
            let before = std::fs::read(path.join("conversation.jsonl")).unwrap();
            for text in [
                "delayed browser inference",
                "/compact retain decisions",
                "/rewind",
            ] {
                let body = json!({"text": text, "target": stale.clone()});
                let (status, accepted) =
                    send(&server, "POST", &format!("/s/{id}/prompt"), Some(body));
                if text.starts_with("/compact") {
                    // No input to give back: the run itself refuses.
                    assert_eq!(status, 200, "{accepted}");
                    let run = accepted["run"].as_u64().unwrap();
                    assert_ne!(run, other.run);
                    let finished = wait_finished(&terminal, run);
                    assert_eq!(finished.error.as_deref(), Some("SessionChanged"));
                    assert!(!finished.recorded);
                    wait_idle(&view);
                } else {
                    assert_eq!(status, 409, "{text}: {accepted}");
                    assert_eq!(accepted["error"], "SessionChanged");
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
    fn views_without_a_receiving_tab_never_claim_or_acknowledge_orphaned_input() {
        // Polled with no browser, evicted after a legacy watch, or read
        // through a legacy socket: the whole text is recoverable elsewhere.
        for mode in ["poll", "evict", "socket"] {
            let (_tmp, server) = offline();
            let id = server.initial.clone();
            let view = server.view(&id).unwrap();
            let text = "not sent\nkeep every line";
            let observer = orphan_input(&view, text);
            if mode == "socket" {
                observer.receive().unwrap();
            }
            let mut watching = (mode != "poll").then(|| watch(&view));
            if mode == "socket" {
                let mut reading = fresh();
                let _ = read(&mut view.lock().unwrap(), &mut reading);
                let _ = read(&mut view.lock().unwrap(), &mut reading);
            } else {
                for _ in 0..3 {
                    view.lock().unwrap().applied();
                }
            }
            assert!(view.lock().unwrap().returned.is_empty(), "{mode} claimed");
            if mode == "evict" {
                drop(watching.take());
                drop(view);
                fill(&server);
                assert!(!server.views.lock().unwrap().entries.contains_key(&id));
            }
            let returned = wait_returned(&observer);
            assert_eq!(returned.text, text);
            let history = session::history(&observer.session, &cancel::CANCELLED).unwrap();
            assert!(
                history.inputs.get(returned.receipt.input).is_some(),
                "{mode} acked"
            );
            drop(watching);
        }
    }

    #[test]
    fn application_ack_requires_the_receiving_tab_and_exact_frozen_generation() {
        let tmp = tempdir();
        let server = server(tmp.path(), "http://127.0.0.1:1", json!({}));
        let view = server.runtime_view();
        let observer = orphan_input(&view, "complete original\nsecond line");
        let token = server.recipient();
        assert_eq!(token.len(), 43);
        let wire = |event: &Value| vec![event.clone()];
        let offered = |events: &[Value]| count(events, "delivery") > 0;
        let request = server.opened(&format!("x-lh-view: {token}\r\n"));
        let events = server.stream(&request, wire, || {}, |_| {}, offered);
        let offer = events.last().unwrap();
        assert_eq!(
            offer["entries"][0]["text"],
            "complete original\nsecond line"
        );
        let receipt: Receipt =
            serde_json::from_value(offer["entries"][0]["receipt"].clone()).unwrap();
        let retained = || {
            let history = session::history(&observer.session, &cancel::CANCELLED).unwrap();
            history.inputs.get(receipt.input).is_some()
        };
        assert!(
            retained(),
            "SSE serialization/write did not retire recovery"
        );
        let (incarnation, generation) = (&offer["incarnation"], &offer["generation"]);
        let ack = json!({"incarnation": incarnation, "recipient": token, "generation": generation});
        let mut wrong_tab = ack.clone();
        wrong_tab["recipient"] = json!(server.recipient());
        let mut wrong_generation = ack.clone();
        wrong_generation["generation"] = json!(offer["generation"].as_u64().unwrap() + 1);
        let mut wrong_authority = ack.clone();
        wrong_authority["incarnation"] = json!("stale");
        for invalid in [wrong_tab, wrong_generation, wrong_authority] {
            assert_ne!(server.post("/ack", &invalid).0, 200);
            assert!(retained());
        }
        // Simulate a lost response: retry the same proof, never another generation.
        assert_eq!(server.post("/ack", &ack).0, 200);
        assert!(!retained(), "only the applied recipient proof writes Acked");
        assert_eq!(server.post("/ack", &ack).0, 200);
        assert!(!retained());
    }

    #[test]
    fn execution_requires_an_explicit_valid_observation_before_cache_or_runtime_work() {
        let (tmp, server) = offline();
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
            for path in [format!("/s/{id}/prompt"), "/s/unreserved/prompt".into()] {
                let status = send(&server, "POST", &path, Some(payload.clone())).0;
                assert_eq!(status, 400, "{payload}");
            }
        }
        assert_eq!(server.views.lock().unwrap().entries.len(), 1);
        assert!(server.view(&id).unwrap().lock().unwrap().client.is_none());
        assert!(!runtime(tmp.path()));
    }

    #[test]
    fn busy_browser_settings_survive_eviction_and_listener_shutdown() {
        let (tmp, peer, server) = entered(vec![asks("pending", "touch never"), finished()]);
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        start_view(
            &mut view.lock().unwrap(),
            Task::Prompt("keep working".into()),
        );
        let target = wait_question(&view);
        let (path, terminal) = {
            let state = view.lock().unwrap();
            (state.path.clone(), terminal(&state))
        };
        drop(view);
        fill(&server);
        let view = server.view(&id).unwrap();
        let name = "survives the HTTP adapter";
        for text in [format!("/name {name}"), "/effort low".into()] {
            let text = Some(json!({ "text": text }));
            let (status, answer) = send(&server, "POST", &format!("/s/{id}/prompt"), text);
            assert_eq!(status, 200, "{answer}");
        }
        let saved = || session::list::recorded(&path).unwrap().1.unwrap();
        assert_ne!(saved().name.as_deref(), Some(name));
        drop(view);
        fill(&server);
        assert!(!server.views.lock().unwrap().entries.contains_key(&id));
        drop(server);
        let (run, id) = (
            target["run"].as_u64().unwrap(),
            target["id"].as_u64().unwrap(),
        );
        assert!(terminal.answer(run, id, Approval::Deny).unwrap());
        wait_for("accepted browser settings were lost", || {
            let settings = saved();
            // The settings and the frame they start are two appends: the
            // frame may land just after.
            let log = records(&path.join("conversation.jsonl"));
            let frame = log.iter().rfind(|record| record["type"] == "frame");
            terminal.status(true).unwrap().busy.is_none()
                && settings.name.as_deref() == Some(name)
                && settings.effort == Some(Effort::Low)
                && frame.is_some_and(|frame| frame["effort"] == "low")
        });
        assert!(!tmp.path().join("never").exists());
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn persistent_listener_autostarts_fresh_phone_work_after_all_runtime_views_and_jobs_exit() {
        let (tmp, peer, server) = served(vec![finished(), finished()], json!({}));
        let first = turn_of(&server, "before runtime exit");
        let control = first.iter().find(|event| event["type"] == "control");
        let old = control.unwrap()["incarnation"].clone();
        wait_for("idle HTTP cache kept the runtime attached", || {
            !runtime(tmp.path())
        });
        let (status, next) = server.prompt("/new after exit");
        assert_eq!(status, 200);
        let destination = next["navigate"].as_str().unwrap();
        let (id, _) = selected(destination).unwrap();
        let receipt = RefCell::new(Value::Null);
        let host = &server.host;
        let events = server.stream(
            &format!("GET /s/{id}/view?from=0 HTTP/1.1\r\nhost: {host}\r\n\r\n"),
            legacy(),
            || {},
            // As a page does: post against the control this stream read.
            |events| {
                if receipt.borrow().is_null()
                    && let Some(control) = events.iter().find(|event| event["type"] == "control")
                {
                    let body = json!({"text": "fresh phone task", "target": target(control)});
                    let (status, accepted) = server.post(&format!("/s/{id}/prompt"), &body);
                    assert_eq!(status, 200, "{accepted}");
                    receipt.replace(accepted);
                }
            },
            |events| count(events, "done") == 1,
        );
        assert_ne!(receipt.borrow()["incarnation"], old);
        assert_eq!(done_of(&events)["outcome"], "completed");
        let log = records(&tmp.path().join("sessions").join(id).join(session::LOG));
        assert!(said_in(&log, "fresh phone task"));
        assert_eq!(log.last().unwrap()["outcome"], "completed");
        assert_eq!(peer.finish().len(), 2);
    }

    fn new_view(dir: &Path) -> View {
        let config = dir.join("config.json");
        let cfg = loaded(&config);
        let (sessions, clock) = (dir.join("sessions"), Clock::test(None));
        View::new(
            cfg,
            &config,
            &sessions,
            None,
            None,
            clock,
            lh_runtime::START,
        )
        .unwrap()
    }
    fn said_in(log: &[Value], text: &str) -> bool {
        log.iter()
            .any(|record| record["message"]["content"] == text)
    }
    fn saved_view(
        dir: &Path,
        name: Option<&str>,
        shell: Option<lh_core::argv::Argv>,
    ) -> (View, PathBuf) {
        let config_path = dir.join("config.json");
        let cfg = loaded(&config_path);
        let path = dir.join("sessions/one");
        file::create_dir(path.parent().unwrap()).unwrap();
        let mut log = begun(&path, &cfg);
        let (name, profile, effort) = (name.map(Into::into), cfg.name.clone(), cfg.effort);
        let settings = Settings {
            name,
            profile,
            effort,
            shell,
        };
        log.append(Record::Settings(settings)).unwrap();
        drop(log);
        let sessions = dir.join("sessions");
        let (clock, start) = (Clock::test(None), lh_runtime::START);
        let view = View::new(
            cfg,
            &config_path,
            &sessions,
            Some(&path),
            None,
            clock,
            start,
        );
        (view.unwrap(), path)
    }

    #[test]
    fn effort_never_skips_records_the_client_has_not_read() {
        let tmp = tempdir();
        let peer = Peer::start(Vec::new());
        remade(tmp.path(), &peer.url, json!({}), "fixture");
        let (mut serve, path) = saved_view(tmp.path(), None, None);
        let bytes = serve
            .client
            .as_ref()
            .unwrap()
            .fixture(vec![said("unseen terminal prompt")])
            .unwrap()
            .end;
        let before = std::fs::read(path.join(session::LOG)).unwrap();
        let mut next = serve.cfg.clone();
        next.set_effort(Effort::Low).unwrap();
        assert_eq!(
            serve.apply_effort(next.clone()).unwrap_err().name(),
            "SessionChanged"
        );
        assert_eq!(
            std::fs::metadata(path.join(session::LOG)).unwrap().len(),
            bytes
        );
        assert_eq!(
            std::fs::read(path.join(session::LOG)).unwrap(),
            before,
            "an unseen revision must not append settings OR a frame"
        );
        let events = current(&mut serve);
        assert!(
            has(
                &events,
                json!({"message": {"content": "unseen terminal prompt"}})
            ),
            "{events:?}"
        );
        serve.applied();
        serve.apply_effort(next).unwrap();
        assert_eq!(serve.cfg.effort, Some(Effort::Low));
    }

    #[test]
    fn a_browser_keeps_the_saved_launcher_and_effort_changes_only_the_effort() {
        let tmp = tempdir();
        let peer = Peer::start(Vec::new());
        remade(tmp.path(), &peer.url, json!({}), "fixture");
        let config_path = tmp.path().join("config.json");
        // An accent pool of RGB colours, so the page is told which one.
        let mut file: Value =
            serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        let pool = [
            "#ff0000", "#00ff00", "#0000ff", "#ffff00", "#00ffff", "#ff00ff",
        ];
        file["colors"] = json!({ "accent": pool });
        write(&config_path, file);
        let launcher: lh_core::argv::Argv = vec!["/bin/sh".into(), "-c".into()].try_into().unwrap();
        let (mut serve, path) = saved_view(tmp.path(), Some("kept"), Some(launcher.clone()));
        // Attaching settles nothing over the saved launcher. The facts carry
        // the config's colours; the page picks the accent by the session's id.
        serve.connected().unwrap();
        let mut reading = fresh();
        let opened = drain(&mut serve, &mut reading);
        let meta = |events: &[Value]| events.iter().find(|e| e["type"] == "meta").cloned();
        let facts = meta(&opened).expect("the facts follow the snapshot");
        if view::page_colors(&serve.cfg).is_some() {
            let colors = serde_json::to_value(&serve.cfg.ui.colors).unwrap();
            assert_eq!(facts["facts"]["colors"], colors);
        }
        let saved = || session::list::recorded(&path).unwrap().1.unwrap();
        assert_eq!(saved().shell, Some(launcher.clone()));
        // The config now names another model: the effort alone changes.
        remade(tmp.path(), &peer.url, json!({}), "edited");
        let mut next = Config::load(&config_path, None).unwrap();
        next.set_effort(Effort::Low).unwrap();
        serve.apply_effort(next).unwrap();
        // The banner hears of the effort without a new snapshot.
        let told = meta(&drain(&mut serve, &mut reading)).expect("changed facts are news");
        assert_eq!(told["facts"]["head"], "fixture low");
        assert_eq!(
            meta(&drain(&mut serve, &mut reading)),
            None,
            "and said once"
        );
        let log = records(&path.join("conversation.jsonl"));
        let frame = log.iter().rev().find(|r| r["type"] == "frame").unwrap();
        assert_eq!(frame["model"], "fixture");
        assert_eq!(frame["effort"], "low");
        assert_eq!(saved().shell, Some(launcher));
        assert_eq!(saved().effort, Some(Effort::Low));
        assert_eq!(saved().name.as_deref(), Some("kept"));
        assert!(peer.finish().is_empty());
    }

    #[test]
    fn detaching_the_browser_preserves_work_for_a_new_view_to_answer() {
        let tmp = tempdir();
        let peer = Peer::start(vec![asks("pending", "touch never"), finished()]);
        remade(tmp.path(), &peer.url, json!({}), "fixture");
        let mut serve = new_view(tmp.path());
        let path = serve.path.clone();
        start_view(&mut serve, Task::Prompt("wait for approval".into()));
        wait_for("no approval published", || {
            serve.applied();
            !serve.pending.is_empty()
        });
        let (cfg, sessions) = (serve.cfg.clone(), serve.sessions.clone());
        drop(serve);
        assert!(session::locked(&path), "detaching cancelled accepted work");
        let clock = Clock::test(None);
        let observer = Client::open(&cfg, &path, &sessions, None, clock, lh_runtime::START);
        let observer = observer.unwrap();
        let questions = observer.status(true).unwrap().questions;
        let question = questions.last().expect("pending request survived detach");
        assert!((observer.answer(question.run, question.id, Approval::Deny)).unwrap());
        wait_stopped(&observer);
        let log = records(&path.join("conversation.jsonl"));
        assert_eq!(log.last().unwrap()["outcome"], "completed");
        assert!(!tmp.path().join("never").exists());
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn a_completed_runtime_accepts_the_full_next_prompt_without_a_local_queue() {
        let tmp = tempdir();
        let peer = Peer::start(vec![finished(), finished()]);
        remade(tmp.path(), &peer.url, json!({}), "fixture");
        let mut serve = new_view(tmp.path());
        let path = serve.path.clone();
        let next = "next prompt\nkeep the entire second line";
        for (prompt, what) in [("first", "first turn"), (next, "next turn")] {
            admitted(&mut serve, prompt);
            wait_for(&format!("{what} did not finish"), || {
                serve.applied();
                !serve.busy
            });
            let _ = current(&mut serve);
            serve.applied();
        }
        let log = records(&path.join("conversation.jsonl"));
        assert_eq!(asked(&log), ["first", next]);
        assert!(!serve.busy);
        assert!(serve.pending.is_empty());
        let entry = fresh_entry(tmp.path());
        let fresh = entry.reserve(None, None).unwrap();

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
        let (host, origin) = ("phone.example:8443", "https://phone.example:8443");
        let request = |host: &str, origin: Option<&str>| {
            let mut headers = vec![
                ("host".into(), host.into()),
                ("content-type".into(), "application/json".into()),
            ];
            headers.extend(origin.map(|origin| ("origin".into(), origin.into())));
            let (method, target) = ("POST".into(), "/s/fixture/cancel".into());
            let body = b"{}".to_vec();
            http::Request {
                method,
                target,
                headers,
                body,
            }
        };
        let refused = |request: &http::Request| authorize(&access, request).unwrap_err().name();
        authorize(&access, &request(host, Some(origin))).unwrap();
        assert_eq!(refused(&request(host, None)), "InvalidOrigin");
        let mut navigation = request(host, None);
        navigation.method = "GET".into();
        navigation.target = "/s/fixture/".into();
        authorize(&access, &navigation).unwrap();
        (navigation.headers).push(("origin".into(), "https://evil.example".into()));
        assert_eq!(refused(&navigation), "InvalidOrigin");
        for host in [
            "127.0.0.1",
            "localhost",
            "phone.example",
            "phone.example:443",
            "PHONE.example:8443",
            "phone.example:8443.evil",
        ] {
            assert_eq!(refused(&request(host, None)), "InvalidHost");
        }
        for origin in [
            "http://phone.example:8443",
            "https://phone.example",
            "https://evil.example",
            "null",
            "https://phone.example:8443/",
        ] {
            assert_eq!(refused(&request(host, Some(origin))), "InvalidOrigin");
        }
        for header in ["host", "origin", "content-type", "sec-fetch-site"] {
            let mut duplicate = request(host, Some(origin));
            let copies = if header == "sec-fetch-site" { 2 } else { 1 };
            for _ in 0..copies {
                (duplicate.headers).push((header.into(), "same-origin".into()));
            }
            assert_eq!(refused(&duplicate), "InvalidRequest");
        }
        let mut cross_site = request(host, Some(origin));
        (cross_site.headers).push(("sec-fetch-site".into(), "cross-site".into()));
        assert_eq!(refused(&cross_site), "InvalidOrigin");
        let mut plain = request(host, Some(origin));
        plain.headers[1].1 = "text/plain".into();
        assert_eq!(refused(&plain), "InvalidContentType");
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
        let (tmp, peer, server) = entered(vec![finished()]);
        let id = server.initial.clone();
        let selected = server.view(&id).unwrap();
        let path = tmp.path().join("http.sock");
        let backend = socket::bind(&path).unwrap();
        assert_eq!(
            std::fs::symlink_metadata(&path).unwrap().mode() & 0o7777,
            0o600
        );
        let listener = http::Listener::Unix(backend.listener.try_clone().unwrap());
        let stop = Arc::new(cancel::Flag::new(false));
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
            let origin = match origin {
                "" => String::new(),
                origin => format!("origin: {origin}\r\n"),
            };
            let length = body.len();
            stream.write_all(format!("{method} /s/{id}/{endpoint} HTTP/1.1\r\nhost: {host}\r\n{origin}content-type: application/json\r\ncontent-length: {length}\r\n\r\n{body}").as_bytes()).unwrap();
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
        let (phone, origin) = ("phone.example", "https://phone.example");
        let missing = r#"{"text":"missing origin"}"#;
        assert_eq!(request("GET", "sessions", "localhost", origin, "").0, 403);
        assert_eq!(
            request("GET", "sessions", phone, "https://evil.example", "").0,
            403
        );
        assert_eq!(request("POST", "prompt", phone, "", missing).0, 403);
        assert_eq!(request("GET", "", phone, "", "").0, 200);
        assert!(
            !runtime(tmp.path()),
            "rejected ingress or navigation attached"
        );
        let state = view_state(&selected);
        let pick = r#"{"name":"effort","argument":""}"#;
        let (status, rows) = request("POST", "pick", phone, origin, pick);
        assert_eq!(status, 200, "{rows}");
        let payload = json!({"text": "through protected backend", "target": target(&state)});
        let (status, accepted) = request("POST", "prompt", phone, origin, &payload.to_string());
        assert_eq!(status, 200, "{accepted}");
        assert!(accepted["run"].is_u64());
        wait_idle(&selected);
        let log = records(&tmp.path().join("sessions").join(&id).join(session::LOG));
        assert!(said_in(&log, "through protected backend"));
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
        let access = Access::local();
        let key = capability(&access);
        let request = |host: &str| http::Request {
            method: "POST".into(),
            target: "/cancel".into(),
            headers: vec![
                ("host".into(), host.into()),
                ("origin".into(), format!("http://{expected}")),
                ("content-type".into(), "application/json".into()),
                ("authorization".into(), key.clone()),
            ],
            body: Vec::new(),
        };
        let guard = |request: &http::Request| authorize(&access, request);
        let refused = |request: &http::Request| guard(request).unwrap_err().name();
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
            assert_eq!(refused(&request(host)), "InvalidHost", "{host}");
        }
        for (at, error) in [(0, "InvalidHost"), (1, "InvalidOrigin")] {
            let mut missing = request(expected);
            missing.headers.remove(at);
            assert_eq!(refused(&missing), error);
        }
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
            assert_eq!(refused(&req), "InvalidRequest", "{key}");
        }
        let mut req = request(expected);
        req.method = "GET".into();
        req.target = "/".into();
        req.headers.remove(1);
        req.headers
            .push(("sec-fetch-site".into(), "cross-site".into()));
        // Navigation may omit Origin, never exact Host.
        assert!(guard(&req).is_ok());
        for path in ["/view", "/sessions", "/artifact/tool-0.bin"] {
            req.target = path.into();
            assert_eq!(refused(&req), "InvalidOrigin", "{path}");
        }
    }

    #[test]
    fn every_route_checks_the_host_and_every_post_requires_json() {
        let (_tmp, _peer, server) = served(Vec::new(), json!({}));
        for (method, path) in [
            ("GET", "/"),
            ("GET", "/sessions"),
            ("GET", "/view"),
            ("GET", "/lh.mjs"),
            ("GET", "/lh.wasm"),
            ("GET", "/lh.css"),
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
        let (_tmp, _peer, server) = served(Vec::new(), json!({}));
        // The view stream names the wire it speaks.
        let head = stream_head(&server, "view");
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains("content-type: text/event-stream"), "{head}");
        let wire = head.lines().any(|line| line == "x-lh-wire: lh-wire-1");
        assert!(wire, "{head}");
        assert!(head.contains("cache-control: no-store"), "{head}");
        assert!(head.contains("x-accel-buffering: no"), "{head}");
        let (status, _) = server.request("GET", "/", None);
        assert_eq!(status, 200);
        // `/` is the capability hop: one session id, one external script, no
        // inline code and no stream of its own.
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        stream
            .write_all(format!("GET / HTTP/1.1\r\nhost: {}\r\n\r\n", server.host).as_bytes())
            .unwrap();
        let mut page = String::new();
        stream.read_to_string(&mut page).unwrap();
        assert!(page.contains("/boot.mjs"), "{page}");
        assert!(!page.contains("new TextDecoder"), "{page}");
        // One policy per page: the module's origin, and nothing framed.
        assert!(
            page.contains("script-src 'self'") && page.contains("frame-ancestors 'none'"),
            "{page}"
        );
        assert_eq!(page.matches("content-security-policy:").count(), 1);
        assert!(page.contains("x-frame-options: DENY"));
        assert!(page.contains("x-content-type-options: nosniff"));
        let (status, settings) = server.request("GET", "/ui", None);
        assert_eq!(status, 200);
        assert!(settings["keys"].is_object());
        for path in ["/commands", "/sessions"] {
            let status = server.request("GET", path, None).0;
            assert_eq!(status, 404, "legacy reads are deleted");
        }
        for status in [
            server.request("GET", "/nope", None).0,
            server.request("POST", "/", None).0,
            server.request("GET", "/artifact/tool-0.bin", None).0,
            server.request("GET", "/artifact/tool-.bin", None).0,
        ] {
            assert!(
                matches!(status, 404 | 405),
                "a request lh does not answer: {status}"
            );
        }
        let traversal = server.request("GET", "/artifact/../conversation.jsonl", None);
        assert_eq!(
            traversal.0, 400,
            "traversal is refused before artifact lookup"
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

    fn asks(id: &str, command: &str) -> Vec<u8> {
        response(&chat(Some(json!([call(0, id, command)]))))
    }
    fn finished() -> Vec<u8> {
        response(&chat(None))
    }
    fn held(reply: String) -> (Peer, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (ready, reached) = mpsc::channel();
        let (release, waiting) = mpsc::channel::<()>();
        let peer = Peer::serve(1, move |_, stream| {
            ready.send(()).unwrap();
            waiting.recv_timeout(HANG).unwrap();
            let _ = stream.write_all(&response(&reply));
        });
        (peer, reached, release)
    }

    #[test]
    fn a_prompt_runs_a_turn_and_the_stream_reports_it() {
        let tmp = tempdir();
        let (peer, reached, release) = held(chat(None));
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let released = std::sync::atomic::AtomicBool::new(false);
        let events = server.events(
            || {
                let (status, body) = server.prompt("hello");
                assert_eq!(status, 200);
                assert_eq!(body["reload"], false);
                reached.recv_timeout(HANG).unwrap();
            },
            |events| {
                // The turn is held at the model, so what the stream reports
                // before the reply is what a client sees while it runs.
                if count(events, "requested") > 0 && !released.swap(true, Ordering::Relaxed) {
                    release.send(()).unwrap();
                }
            },
            ended,
        );
        assert_eq!(count(&events, "requested"), 1, "{events:?}");
        assert_eq!(count(&events, "generating"), 1, "{events:?}");
        let texts = events.iter().filter(|event| event["type"] == "text");
        let text: String = texts
            .map(|event| event["content"].as_str().unwrap())
            .collect();
        assert_eq!(text, "finished", "{events:?}");
        assert_eq!(done_of(&events)["outcome"], "completed");
        // The same records the terminal UI keeps, and the listing.
        let log = server.log();
        assert!(has(
            &log,
            json!({"type": "message", "message": {"content": "hello"}})
        ));
        assert!(has(&log, json!({"type": "done", "outcome": "completed"})));
        let list = server.observation();
        let (status, rows) = server.post("/pick", &json!({"name": "session", "argument": ""}));
        assert_eq!(status, 200);
        assert_eq!(rows[0]["value"], list["current"]);
        assert_eq!(rows[0]["current"], true);
        assert_eq!(rows[0]["running"], false);
        assert!(rows[0]["detail"].as_str().unwrap().contains("fixture"));
        assert!(rows[0].get("cwd").is_none(), "{rows}");
    }

    #[test]
    fn answers_are_once_only_and_never_apply_to_the_next_turn() {
        let tmp = tempdir();
        let first = format!("touch {}/first", tmp.path().display());
        let replies = [
            asks("first", &first),
            finished(),
            asks("second", "touch never"),
        ];
        let peer = Peer::start([replies.as_slice(), &[finished()]].concat());
        let server = server(tmp.path(), &peer.url, json!({}));
        let first = RefCell::new(Value::Null);
        server.prompted("first", |event| {
            first.replace(event.clone());
            let body = answer(event, "allow");
            assert_eq!(server.post("/answer", &body).1["ok"], true);
            assert_eq!(server.post("/answer", &body).1["ok"], false);
        });
        assert!(tmp.path().join("first").is_file());
        let first = first.into_inner();
        assert!(first["id"].is_u64());
        let second = Cell::new(None);
        server.prompted("second", |event| {
            let id = event["id"].as_u64().unwrap();
            second.set(Some(id));
            assert_ne!(id, first["id"].as_u64().unwrap());
            assert_eq!(
                server.post("/answer", &answer(&first, "allow")).1["ok"],
                false
            );
            assert!(!tmp.path().join("never").exists());
            assert_eq!(server.post("/answer", &answer(event, "deny")).1["ok"], true);
        });
        assert!(second.get().is_some());
        assert!(!tmp.path().join("never").exists());
        assert_eq!(peer.finish().len(), 4);
    }

    #[test]
    fn the_browser_answers_a_terminal_started_turn_and_queues_in_the_same_runtime() {
        let tmp = tempdir();
        let approved = format!("touch {}/approved", tmp.path().display());
        let peer = Peer::start(vec![asks("shared", &approved), finished()]);
        let server = server(tmp.path(), &peer.url, json!({}));
        // No browser views or jobs exist: foreground serve still holds a
        // reachable runtime view, and this independently opened terminal
        // client can start work in its selected session.
        let terminal = server.other_view();
        let receipt = begin(&terminal, Task::Prompt("from terminal".into()), Some(0)).unwrap();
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
                    assert_eq!(server.post("/answer", &payload).0, 400);
                }
                for payload in [
                    json!({}), json!({"incarnation": incarnation}), json!({"run": run}),
                    json!({"incarnation": incarnation, "run": null}),
                    json!({"incarnation": incarnation, "run": 0}),
                ] {
                    assert_eq!(server.post("/cancel", &payload).0, 400);
                }
                let still_waiting = terminal.status(true).unwrap();
                assert_eq!(still_waiting.busy, Some(run));
                assert_eq!(still_waiting.questions.len(), 1);
                assert!(!tmp.path().join("approved").exists());
                let target = server.target();
                assert_eq!(target["run"], run);
                assert_eq!(target["incarnation"], incarnation);
                let (status, accepted) = server.prompt(queued);
                assert_eq!(status, 200);
                assert_eq!(accepted["queued"], true);
                assert_eq!(accepted["run"], run);
                assert_eq!(accepted["incarnation"], incarnation);
                // Reused approval ids are harmless across incarnations,
                // and a right id with the wrong run is never retargeted.
                for payload in [
                    json!({"incarnation": "previous-runtime", "run": run, "id": id, "choice": "allow"}),
                    json!({"incarnation": incarnation, "run": run + 1, "id": id, "choice": "allow"}),
                ] {
                    let (status, reply) = server.post("/answer", &payload);
                    assert_eq!(status, 200);
                    assert_eq!(reply["ok"], false);
                }
                assert!(!tmp.path().join("approved").exists());
                assert_eq!(server.post("/answer", &answer(event, "allow")).1["ok"], true);

            },
            ended,
        );
        assert!(acted.get(), "{events:?}");
        assert!(tmp.path().join("approved").is_file());
        let log = server.log();
        assert_eq!(asked(&log), ["from terminal", queued]);
        assert!(has(
            &log,
            json!({"type": "policy", "approval": "allow_once"})
        ));
        assert_eq!(count(&events, "started"), 1);
        assert_eq!(count(&events, "done"), 1);
        assert_eq!(matching(&events, finished_message()), 1);
        assert_eq!(done_of(&events)["outcome"], "completed");
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn an_approval_answered_in_another_runtime_view_is_resolved_live() {
        let (tmp, peer, server) =
            served(vec![asks("shared", "touch never"), finished()], json!({}));
        let terminal = server.other_view();
        let receipt = begin(&terminal, Task::Prompt("terminal approval".into()), Some(0)).unwrap();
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
                        .status(true)
                        .unwrap()
                        .questions
                        .pop()
                        .expect("same shared request");
                    assert_eq!((question.run, question.id), (receipt.run, id));
                    assert!(terminal.answer(question.run, id, Approval::Deny).unwrap());
                    answered.set(Some(id));
                }
            },
            |events| count(events, "done") > 0 && count(events, "resolved") > 0,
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
        let (tmp, peer, server) = served(
            vec![
                asks("first", "touch never-first"),
                asks("second", "touch never-second"),
            ],
            json!({}),
        );
        let terminal = server.other_view();
        let first = begin(
            &terminal,
            Task::Prompt("first terminal turn".into()),
            Some(0),
        )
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
                    // A turn with no running child stops whole.
                    assert_eq!(
                        server.post("/cancel", &stale).1,
                        json!({"ok": true, "children": 0})
                    );
                    cancelled.set(true);
                }
            },
            |events| {
                count(events, "done") > 0 && count(events, "resolved") > 0 && idle(events).is_some()
            },
        );
        assert!(
            has(&events, json!({"type": "done", "error": "Cancelled"})),
            "{events:?}"
        );
        assert_eq!(terminal.status(true).unwrap().busy, None);
        let second = begin(&terminal, Task::Prompt("second terminal turn".into()), None).unwrap();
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
                assert_eq!(server.post("/cancel", &stale).1["ok"], false);
                let wrong_runtime = json!({"incarnation": "previous-runtime", "run": second.run});
                assert_eq!(server.post("/cancel", &wrong_runtime).1["ok"], false);
                assert_eq!(terminal.status(true).unwrap().busy, Some(second.run));
                let target = json!({"incarnation": event["incarnation"], "run": event["run"]});
                assert_eq!(server.post("/cancel", &target).1["ok"], true);
            },
            |events| count(events, "done") > 0 && count(events, "resolved") > 0,
        );
        assert!(has(&events, json!({"type": "done", "error": "Cancelled"})));
        assert!(!tmp.path().join("never-first").exists());
        assert!(!tmp.path().join("never-second").exists());
        let log = server.log();
        assert_eq!(
            matching(&log, json!({"type": "done", "error": "Cancelled"})),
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
        let (_tmp, _peer, server) = served(vec![asks("call-1", "echo never")], json!({}));
        let cancelled = Cell::new(false);
        let events = server.events(
            || assert_eq!(server.prompt("run it").0, 200),
            |events| {
                if !cancelled.get() && count(events, "approval") > 0 {
                    server.clock.advance(Duration::from_secs(3600));
                    let (_, body) = server.post("/cancel", &server.target());
                    assert_eq!(body["ok"], true, "a browser deadline cancelled shared work");
                    cancelled.set(true);
                }
            },
            ended,
        );
        assert!(count(&events, "approval") > 0, "{events:?}");
        let done = done_of(&events);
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
            let _ = stream.write_all(&finished());
        });
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        let events = server.events(
            || {
                assert_eq!(server.prompt("one").0, 200);
                let (code, admission) = server.prompt("two");
                assert_eq!(code, 200);
                assert_eq!(admission["queued"], true);
                assert!(admission["receipt"]["input"].as_u64().is_some());
                assert!(admission["log_end"].as_u64().is_some());
                let shared = server.view.upgrade().unwrap();
                let view = shared.lock().unwrap();
                let public = serde_json::to_string(&(view.status(), &view.notes)).unwrap();
                assert!(
                    !public.contains("two"),
                    "an unconsumed body is not a public status/note: {public}"
                );
                drop(view);
                release.send(()).unwrap();
            },
            |_| {},
            ended,
        );
        assert!(
            !has(&events, json!({"type": "note", "content": "queued: two"})),
            "{events:?}"
        );
        let done = done_of(&events);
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
        let (peer, received, release) = held(chat(None));
        let server = server(tmp.path(), &peer.url, json!({"shell": "allow"}));
        // Only a receiving tab is given input back.
        let request = server.opened(&format!("x-lh-view: {}\r\n", server.recipient()));
        let mut stopped = false;
        let events = server.stream(
            &request,
            legacy(),
            || assert_eq!(server.prompt("slow").0, 200),
            |events| {
                if !stopped && count(events, "message") > 0 {
                    stopped = true;
                    received.recv_timeout(HANG).unwrap();
                    assert_eq!(server.prompt("second").0, 200);
                    assert_eq!(server.post("/cancel", &server.target()).1["ok"], true);
                    release.send(()).unwrap();
                }
            },
            |events| {
                let ended = has(events, json!({"type": "done", "error": "Cancelled"}));
                // The prompt the turn never took comes back rather than
                // vanishing, with the turn's own report.
                let returned = events.iter().any(|event| {
                    event["type"] == "delivery" && event["entries"][0]["text"] == "second"
                });
                ended && returned
            },
        );
        assert!(
            !has(
                &events,
                json!({"type": "note", "content": "queued: second"})
            ),
            "{events:?}"
        );
    }

    #[test]
    fn a_command_that_writes_the_log_leaves_the_next_turn_able_to_run() {
        let (_tmp, _peer, server) = served(vec![finished(), finished()], json!({"shell": "allow"}));
        // The first turn is the one that makes the session.
        assert_eq!(done_of(&turn_of(&server, "hello"))["outcome"], "completed");
        // Changing effort records the settings and a new request frame.
        let before = server.log().len();
        let (status, body) = server.prompt("/effort low");
        assert_eq!(status, 200);
        assert_eq!(body["reload"], true);
        let log = server.log();
        assert!(log.len() > before, "the frame was recorded");
        assert_eq!(count(&log[before..], "settings"), 1);
        let events = turn_of(&server, "again");
        assert_eq!(done_of(&events)["outcome"], "completed", "{events:?}");
    }

    #[test]
    fn the_browser_cannot_change_profile_directly_or_through_a_session() {
        let (tmp, _peer, server) = served(vec![finished()], json!({}));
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
            shell: None,
        }))
        .unwrap();
        drop(view);
        let path = tmp.path().join("config.json");
        let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        config["profiles"]["other"] = config["profiles"]["fixture"].clone();
        write(&path, config.clone());
        for text in ["/profile fixture", "/profile other", "/session other"] {
            let (status, body) = server.prompt(text);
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
        // A session whose profile is gone names that, not a mismatch.
        let (status, body) = server.prompt("/session other");
        assert_eq!(status, 400);
        assert_eq!(body["error"], "UnknownProfile");
        let list = server.observation();
        assert_ne!(list["current"], "other");
        let (status, choices) = server.post("/pick", &json!({"name": "session", "argument": ""}));
        assert_eq!(status, 200);
        let other = json!({"value": "other"});
        assert!(!has(choices.as_array().unwrap(), other), "{choices}");
    }

    #[test]
    fn rewind_returns_the_complete_prompt_only_to_its_requester_without_reload() {
        let (_tmp, server) = offline();
        let shared = server.view(&server.initial).unwrap();
        let _pin = watch(&shared);
        let first = "requester-only first é中\nsecond private line\n\nlast private line";
        let mut requester = fresh();
        let mut observer = fresh();
        {
            let mut state = shared.lock().unwrap();
            let mut log = begun(&state.path, &state.cfg);
            log.append(Record::Settings(state.settings())).unwrap();
            log.append(said(first)).unwrap();
            log.append(said("a later removed prompt")).unwrap();
            drop(log);
            state.connected().unwrap();
            drain(&mut state, &mut requester);
            drain(&mut state, &mut observer);
        }
        let path = format!("/s/{}/prompt", server.initial);
        let rewind = json!({"text": "/rewind 2", "target": target(&view_state(&shared))});
        let (status, answer) = send(&server, "POST", &path, Some(rewind));
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["rewound"], first);
        assert_eq!(answer["reload"], false);
        assert!(answer.get("receipt").is_none(), "rewind is not admission");
        assert!(answer.get("navigate").is_none());
        let mut state = shared.lock().unwrap();
        state.applied();
        let requester_events = drain(&mut state, &mut requester);
        let observer_events = drain(&mut state, &mut observer);
        // The page cannot fold an edit record, so the head it supersedes goes
        // out whole: the observer's window is replaced, and it reads the kept
        // prompt again.
        assert!(
            (observer_events.iter()).any(|event| event["type"] == "reset"),
            "the observer's window is replaced: {observer_events:?}"
        );
        assert!(
            !has(
                &observer_events,
                json!({"type": "recorded", "record": {"type": "edit"}})
            ),
            "no edit record reaches a page: {observer_events:?}"
        );
        for events in [&requester_events, &observer_events] {
            let encoded = serde_json::to_string(events).unwrap();
            for private in first.lines().filter(|line| !line.is_empty()) {
                assert!(
                    !encoded.contains(private),
                    "private rewind body leaked: {events:?}"
                );
            }
            assert!(events.iter().all(|event| event["type"] != "delivery"));
        }
        assert!(
            state
                .notes
                .iter()
                .any(|(_, note)| note == "dropped 2 prompts")
        );
    }

    #[test]
    fn a_command_runs_and_says_what_it_did() {
        let (_tmp, _peer, server) = served(Vec::new(), json!({"shell": "allow"}));
        for (line, reload) in [("/name plan", true), ("/help", false)] {
            let (status, body) = server.prompt(line);
            assert_eq!((status, &body["reload"]), (200, &json!(reload)), "{line}");
        }
        for (line, name) in [
            ("/bogus", "UnknownCommand"),
            ("/q", "UnsupportedCommand"),
            ("/profile fixture", "UnsupportedCommand"),
            ("/archive", "UnsupportedCommand"),
            ("/delete", "UnsupportedCommand"),
            ("/shell ./sh\n-c", "InvalidArgv"),
        ] {
            let (status, body) = server.prompt(line);
            assert_eq!(status, 400, "{line}");
            assert_eq!(body["error"], name);
        }
        // A command that cannot work yet says which.
        let (status, body) = server.prompt("/rewind 1");
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["error"], "NothingToRewind");
        // A session that does not exist yet keeps its name for its first turn.
        let list = server.observation();
        assert_eq!(list["name"], "plan");
        // `/shell` alone returns the shell in effect, as text to change and
        // send back; `/shell TEXT` sets it, one word per line.
        let (status, body) = server.prompt("/shell");
        assert_eq!(status, 200, "{body}");
        let shell = body["rewound"].as_str().unwrap().to_owned();
        assert!(shell.starts_with("/shell\n"), "{shell}");
        assert_eq!(server.prompt("/shell /bin/sh\n-c").1["reload"], true);
        let body = server.prompt("/shell").1;
        assert_eq!(body["rewound"], "/shell\n/bin/sh\n-c\n");
    }

    fn said(text: &str) -> Record {
        let message = Message::text(Role::User, text.into());
        Record::Message {
            input: None,
            message,
        }
    }
    fn replied(text: &str) -> Record {
        let message = Message::text(Role::Assistant, text.into());
        Record::Message {
            input: None,
            message,
        }
    }

    fn named(name: &str) -> Record {
        Record::Settings(Settings {
            name: Some(name.into()),
            profile: "fixture".into(),
            effort: None,
            shell: None,
        })
    }
    fn turn_of(server: &Server, prompt: &str) -> Vec<Value> {
        server.prompted(prompt, |_| {})
    }
    fn done_of(events: &[Value]) -> &Value {
        (events.iter().rfind(|event| event["type"] == "done")).expect("a done event")
    }
    fn ended(events: &[Value]) -> bool {
        count(events, "done") > 0 && idle(events).is_some()
    }
    /// The last target the stream named, when it names no run and no status
    /// after it says one runs: the frame a change comes in may end with
    /// either.
    fn idle(events: &[Value]) -> Option<&Value> {
        let at = events
            .iter()
            .rposition(|event| event["type"] == "control")?;
        let control = &events[at];
        let quiet = (events[at + 1..].iter())
            .all(|event| event["type"] != "status" || event["busy"] == false);
        (control["run"].is_null() && quiet).then_some(control)
    }
    /// The authority's events in the vocabulary the older serve tests use.
    /// The production client reads the authority wire directly; this is only
    /// the test stream's adapter. Each connection owns one bounded seed decoder.
    fn legacy() -> impl FnMut(&Value) -> Vec<Value> {
        let mut seed = None;
        move |event| {
            if let Some(record) = head(&mut seed, event) {
                return vec![record];
            }
            match event["type"].as_str() {
                Some("live") => {
                    let live = &event["live"];
                    match live["type"].as_str() {
                        Some("state") => vec![json!({
                            "type": match live["name"].as_str() {
                                Some("requested" | "Requested") => "requested",
                                Some("generating" | "Generating") => "generating",
                                Some("dropping" | "Dropping") => "dropped",
                                Some("compacting" | "Compacting") => "compacting",
                                _ => "state",
                            }
                        })],
                        Some("delta") => vec![json!({
                            "type": if live["kind"] == "reasoning" { "reasoning" } else { "text" },
                            "content": live["content"],
                        })],
                        Some("note") => vec![json!({
                            "type": if live["level"] == "warning" { "warning" } else { "note" },
                            "content": live["content"],
                        })],
                        Some("compacted") => vec![json!({
                            "type": "compacted",
                            "removed": live["removed"],
                            "failure": live["failure"],
                        })],
                        _ => vec![live.clone()],
                    }
                }
                Some("notice") => vec![json!({
                    "type": if event["level"] == "warning" { "warning" } else { "note" },
                    "content": event["text"],
                })],
                Some("reset") => vec![json!({"type": "reset"})],
                Some("snapshot" | "projection" | "settings" | "meta") => Vec::new(),
                _ => vec![event.clone()],
            }
        }
    }
    fn has(events: &[Value], pattern: Value) -> bool {
        events.iter().any(|event| fits(event, &pattern))
    }
    fn first<'a>(events: &'a [Value], kind: &str, what: &str) -> &'a Value {
        (events.iter().find(|event| event["type"] == kind)).expect(what)
    }
    fn matching(events: &[Value], pattern: Value) -> usize {
        events.iter().filter(|event| fits(event, &pattern)).count()
    }
    fn finished_message() -> Value {
        json!({"type": "message", "message": {"role": "assistant", "content": "finished"}})
    }
    fn fits(value: &Value, pattern: &Value) -> bool {
        match pattern.as_object() {
            Some(fields) => (fields.iter()).all(|(key, field)| fits(&value[key], field)),
            None => value == pattern,
        }
    }
    fn count(events: &[Value], kind: &str) -> usize {
        (events.iter())
            .filter(|event| event["type"] == kind)
            .count()
    }
    /// Whether the view stream recorded one turn end and then said status.
    fn settled(events: &[Value]) -> bool {
        let last = events.last().is_some_and(|event| event["type"] == "status");
        recorded_with(events, "done").len() == 1 && last
    }
    fn recorded(events: &[Value]) -> Vec<Value> {
        let mut seed = None;
        let records = events
            .iter()
            .filter_map(|event| head(&mut seed, event))
            .collect();
        assert!(
            seed.as_ref().is_none_or(|seed| seed.pending().is_none()),
            "the captured seed must be fully materialized"
        );
        records
    }
    /// Share the real bounded decoder between both fixture adapters. A
    /// descriptor publishes no records; a reset replaces unfinished scratch.
    fn head(seed: &mut Option<lh_core::projection::Seed>, event: &Value) -> Option<Value> {
        match event["type"].as_str() {
            Some("snapshot" | "reset") => {
                let snapshot = if event["type"] == "reset" {
                    &event["snapshot"]
                } else {
                    event
                };
                *seed = Some(
                    lh_core::projection::Seed::new(
                        serde_json::from_value(snapshot["head"].clone()).unwrap(),
                    )
                    .unwrap(),
                );
                None
            }
            Some("projection") => seed
                .as_mut()
                .expect("a projection follows its descriptor")
                .push(serde_json::from_value(event["fragment"].clone()).unwrap())
                .unwrap()
                .map(|record| serde_json::to_value(record).unwrap()),
            Some("recorded") => {
                assert!(
                    seed.as_ref().is_none_or(|seed| seed.pending().is_none()),
                    "durable records follow the completed seed"
                );
                Some(event["record"].clone())
            }
            _ => None,
        }
    }
    fn recorded_with<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
        (events.iter())
            .filter(|event| event["type"] == "recorded" && event["record"]["type"] == kind)
            .collect()
    }
    fn asked(events: &[Value]) -> Vec<&str> {
        (events.iter())
            .filter(|event| event["type"] == "message" && event["message"]["role"] == "user")
            .filter_map(|event| event["message"]["content"].as_str())
            .collect()
    }

    #[test]
    fn another_views_records_reach_the_stream_in_order() {
        let (_tmp, _peer, server) = served(vec![finished(), finished()], json!({"shell": "allow"}));
        // One turn makes the session this server serves.
        turn_of(&server, "hello");
        let view = server.other_view();
        let events = server.events(
            || {
                view.fixture(vec![said("from the terminal")]).unwrap();
                view.fixture(vec![named("shared")]).unwrap();
                // The owner publishes both changes to every watch.
            },
            |_| {},
            // The note follows the owner's facts, the record the log: wait
            // for both.
            |events| {
                has(events, json!({"type": "note", "content": "name shared"}))
                    && count(events, "settings") > 0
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
            has(&events, json!({"type": "note", "content": "name shared"})),
            "{events:?}"
        );
        let list = server.observation();
        assert_eq!(list["name"], "shared");
        // What a client read is what this server has seen: a prompt of its
        // own runs, though the log grew under it.
        drop(view);
        let events = turn_of(&server, "mine");
        let done = done_of(&events);
        assert_eq!(done["outcome"], "completed", "{events:?}");
    }

    #[test]
    fn a_prompt_the_client_has_not_read_the_log_for_is_refused() {
        let (_tmp, peer, server) = entered(vec![finished(), finished()]);
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        let terminal = {
            let mut state = view.lock().unwrap();
            state.connected().unwrap();
            terminal(&state)
        };
        let first = {
            let mut state = view.lock().unwrap();
            admitted(&mut state, "hello")
        };
        completed(&terminal, first.run);
        wait_idle(&view);
        let _ = current(&mut view.lock().unwrap());
        let (target, path) = (
            target(&view_state(&view)),
            view.lock().unwrap().path.clone(),
        );
        terminal.fixture(vec![said("from the terminal")]).unwrap();
        let before = std::fs::read(path.join("conversation.jsonl")).unwrap();
        // Deterministically reproduce a client that reads the log after
        // another view wrote it, without waiting for idle expiry.
        view.lock().unwrap().follow();
        let mine = json!({"text": "mine", "target": target});
        let (status, accepted) = send(&server, "POST", &format!("/s/{id}/prompt"), Some(mine));
        // Refused before acceptance: the requester keeps its text.
        assert_eq!(status, 409, "{accepted}");
        assert_eq!(accepted["error"], "SessionChanged");
        wait_idle(&view);
        let mut state = view.lock().unwrap();
        let refused = current(&mut state);
        assert_eq!(asked(&refused), ["hello", "from the terminal"]);
        let failed = refused
            .iter()
            .position(|event| {
                event["type"] == "status" && event["failure"]["error"] == "SessionChanged"
            })
            .unwrap();
        let unseen = refused
            .iter()
            .position(|event| event["message"]["content"] == "from the terminal")
            .unwrap();
        assert!(failed > unseen, "{refused:?}");
        // Complete status can repeat when warming diagnostics change. It
        // must still describe only this refused run; the core deduplicates
        // that run's failure rather than depending on packet counts.
        let failed_runs = refused
            .iter()
            .filter(|event| event["failure"]["error"] == "SessionChanged")
            .map(|event| event["failure"]["run"].as_u64())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(failed_runs.len(), 1, "{refused:?}");
        assert!(!failed_runs.contains(&Some(first.run)));
        assert_eq!(
            std::fs::read(path.join("conversation.jsonl")).unwrap(),
            before
        );
        // Only an explicit observation of the delivered log permits retry.
        let _ = current(&mut state);
        let receipt = admitted(&mut state, "mine");
        drop(state);
        completed(&terminal, receipt.run);
        wait_idle(&view);
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn a_turn_reports_each_of_its_records_once() {
        let (tmp, peer, server) = served(vec![finished(), finished()], json!({"shell": "allow"}));
        let events = turn_of(&server, "hello");
        assert_eq!(count(&events, "started"), 1, "{events:?}");
        assert_eq!(count(&events, "done"), 1, "{events:?}");
        assert_eq!(asked(&events), ["hello"]);
        // Observe authority exit without upgrading the adapter's weak Arc:
        // even a short-lived upgrade can repeatedly coincide with the idle
        // tick and prevent the detach this assertion is waiting for.
        wait_for("idle browser kept the authority attached", || {
            !runtime(tmp.path())
        });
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
                let (status, accepted) = server.post("/prompt", &json!({
                    "text": "again",
                    "target": {"incarnation": control["incarnation"], "run": null, "seen": control["seen"]},
                }));
                assert_eq!(status, 200, "{accepted}");
                assert_eq!(accepted["queued"], false);
                admission.replace(accepted);
            },
            |events| {
                let accepted = admission.borrow();
                let Some(run) = accepted["run"].as_u64() else { return false; };
                let live = &events[snapshot.get()..];
                let targeted = live.iter().position(|event| event["type"] == "control"
                    && event["incarnation"] == accepted["incarnation"] && event["run"] == run);
                let prompt = live.iter().position(|event| event["type"] == "message"
                    && event["message"]["role"] == "user" && event["message"]["content"] == "again");
                targeted.zip(prompt).is_some_and(|(targeted, prompt)| targeted < prompt
                    && live[prompt + 1..].iter().any(|event| event["type"] == "done")
                    && idle(live).is_some_and(|control| control["incarnation"] == accepted["incarnation"]))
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
        assert_eq!(matching(live, finished_message()), 1);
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
                extra.iter().all(|event| event["type"] != "recorded"),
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
        let (_tmp, _peer, server) = served(vec![finished()], json!({"shell": "allow"}));
        // Exercise transport reconnect within a retained adapter. Idle
        // eviction/reattachment legitimately resets history and is covered
        // separately; keep it out of this exact-cursor assertion.
        let _adapter = server.view.upgrade().unwrap();
        turn_of(&server, "hello");
        let view = server.other_view();
        let first = server.events(
            || {
                view.fixture(vec![said("one")]).unwrap();
            },
            |_| {},
            |events| count(events, "message") == 1,
        );
        assert_eq!(count(&first, "reset"), 0, "{first:?}");
        assert_eq!(asked(&first), ["one"]);
        let last = server.at.borrow().clone();
        // Another view appends while nothing reads; the client comes back
        // with the id of the last event it read, and reads only what came
        // after it.
        view.fixture(vec![said("two")]).unwrap();
        let second = server.resumed(&last, |_| {}, |events| count(events, "message") == 1);
        assert_eq!(count(&second, "reset"), 0, "{second:?}");
        assert_eq!(asked(&second), ["two"], "{second:?}");
    }

    fn thinking(secret: &str) -> String {
        let values = vec![
            json!({"type":"message_start","message":{"id":"msg-fixture","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":secret}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"synthetic-signature"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"finished"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ];
        lh_testkit::named(&values)
    }

    #[test]
    fn the_view_stream_sends_a_bounded_snapshot_and_the_records_a_view_folds() {
        let (_tmp, _peer, server) = served(vec![finished(), finished()], json!({"shell": "allow"}));
        let events = server.view(
            || assert_eq!(server.prompt("hello").0, 200),
            |_| {},
            settled,
        );
        // The bounded state comes first, and it is not a reset: this client
        // had no place in the session to replace.
        assert_eq!(events[0]["type"], "snapshot", "{events:?}");
        assert!(events[0]["incarnation"].is_string(), "{events:?}");
        assert_eq!(events[0]["run"], Value::Null);
        assert_eq!(events[0]["busy"], false);
        assert_eq!(events[0]["cursor"], json!({"log": 0, "live": 0}));
        assert_eq!(count(&events, "reset"), 0, "{events:?}");
        // What the log holds, as the wire carries it: the prompt, the reply,
        // and how the turn ended, each at the offset it ends at.
        let records = recorded(&events);
        for (role, content) in [("user", "hello"), ("assistant", "finished")] {
            let message = json!({"type": "message", "message": {"role": role, "content": content}});
            assert!(has(&records, message), "{events:?}");
        }
        assert_eq!(recorded_with(&events, "started").len(), 1, "{events:?}");
        let done = recorded_with(&events, "done");
        assert_eq!(done.len(), 1, "{events:?}");
        assert_eq!(done[0]["record"]["outcome"], "completed");
        // The wrapper carries the log offset the record ends at.
        assert!(done[0]["at"].as_u64().is_some(), "{}", done[0]);
        // What no view may see stays in the authority.
        let wire = serde_json::to_string(&events).unwrap();
        assert!(!wire.contains("provider_state"), "{wire}");
        assert!(!wire.contains(r#""frame""#), "{wire}");
        assert!(!wire.contains(r#""trace""#), "{wire}");
        // The live lines arrive as the authority wrote them, never as the
        // old turn's own events.
        for tag in ["text", "requested", "generating", "compacted", "warning"] {
            assert_eq!(count(&events, tag), 0, "{tag} in {events:?}");
        }
        assert!(
            has(
                &events,
                json!({"type": "live", "live": {"type": "delta", "kind": "text", "content": "finished"}})
            ),
            "{events:?}"
        );
        // The last word is what the authority holds at this moment, not a delta.
        let status = events.last().unwrap();
        assert_eq!(status["type"], "status");
        assert_eq!(status["returned"], json!([]));
    }

    #[test]
    fn the_view_stream_redacts_reasoning_and_provider_state() {
        const SECRET: &str = "synthetic-secret-0123456789";
        let tmp = tempdir();
        let (peer, reached, release) = held(thinking(SECRET));
        let claude = Some("anthropic_messages");
        remade_wire(tmp.path(), &peer.url, json!({}), "fixture", claude);
        let server = listen(tmp.path());
        let released = std::sync::atomic::AtomicBool::new(false);
        let events = server.view(
            || {
                assert_eq!(server.prompt("think").0, 200);
                reached.recv_timeout(HANG).unwrap();
            },
            |events| {
                // Held at the model, so the stream reports the thinking as it
                // happens, which is where its text could leak.
                if has(events, json!({"type": "live", "live": {"type": "state"}}))
                    && !released.swap(true, Ordering::Relaxed)
                {
                    release.send(()).unwrap();
                }
            },
            settled,
        );
        let wire = serde_json::to_string(&events).unwrap();
        assert!(!wire.contains(SECRET), "{wire}");
        assert!(!wire.contains("provider_state"), "{wire}");
        assert!(!wire.contains("synthetic-signature"), "{wire}");
        // The activity is still there, without the words it arrived with.
        assert!(
            has(
                &events,
                json!({"type": "live", "live": {"kind": "reasoning", "content": ""}})
            ),
            "{events:?}"
        );
        // The answer itself does arrive.
        assert!(has(&recorded(&events), finished_message()), "{events:?}");
    }

    #[test]
    fn a_log_a_turn_made_but_has_not_begun_is_a_session_not_begun() {
        let (_tmp, _peer, server) = served(Vec::new(), json!({}));
        let list = server.observation();
        let incarnation = list["incarnation"].as_str().unwrap().to_owned();
        let session = server.session();
        lh_host::file::create_dir(&session).unwrap();
        // The empty log a turn makes before it writes the header.
        lh_host::file::create_file(&session.join("conversation.jsonl"), b"").unwrap();
        for at in ["0".to_owned(), format!("{incarnation}:10:1:0")] {
            server.at.replace(at);
            let events = server.view(
                || {},
                |_| {},
                |events| events.last().is_some_and(|event| event["type"] == "status"),
            );
            assert_eq!(events.last().unwrap()["busy"], false, "{events:?}");
        }
    }

    #[test]
    fn a_view_cursor_this_log_no_longer_holds_resets_from_a_bounded_snapshot() {
        let (_tmp, _peer, server) = served(vec![finished()], json!({"shell": "allow"}));
        turn_of(&server, "hello");
        let list = server.observation();
        let incarnation = list["incarnation"].as_str().unwrap().to_owned();
        assert_eq!(incarnation.len(), 43);
        let length = std::fs::read(server.session().join("conversation.jsonl"))
            .unwrap()
            .len() as u64;
        // A place this log does not go on from: a client that shows what it
        // had is told to replace it with the bounded session.
        server
            .at
            .replace(format!("{incarnation}:{}:1:0", length + 10));
        let events = server.view(
            || {},
            |_| {},
            |events| events.last().is_some_and(|event| event["type"] == "status"),
        );
        assert_eq!(events[0]["type"], "reset", "{events:?}");
        let snapshot = &events[0]["snapshot"];
        assert_eq!(snapshot["incarnation"], incarnation.as_str());
        assert_eq!(snapshot["cursor"], json!({"log": 0, "live": 0}));
        assert_eq!(snapshot["seen"], 0);
        assert_eq!(snapshot["head"]["end"], length);
        assert_eq!(snapshot["busy"], false);
        // Decode every seed seam before checking the actual resumable cursor.
        // Neither the descriptor nor this adapter advances it on the wire.
        let records = recorded(&events);
        let last_part = events
            .iter()
            .rposition(|event| event["type"] == "projection")
            .expect("the nonempty seed arrives as projection fragments");
        let control = events[last_part + 1..]
            .iter()
            .find(|event| event["type"] == "control")
            .expect("the completed seed publishes its control boundary");
        assert_eq!(control["seen"], length);
        assert_eq!(
            Cursor::parse(Some(server.at.borrow().as_str()))
                .unwrap()
                .log,
            length
        );
        // A client with no cursor at all starts from the same bounded state,
        // without being told to replace anything.
        server.at.replace("0".into());
        let fresh = server.view(
            || {},
            |_| {},
            |events| events.last().is_some_and(|event| event["type"] == "status"),
        );
        assert_eq!(fresh[0]["type"], "snapshot", "{fresh:?}");
        assert_eq!(count(&fresh, "reset"), 0, "{fresh:?}");
        // The bounded session follows the reset, and the prompt is in it.
        let prompts: Vec<&str> = records
            .iter()
            .filter(|record| record["type"] == "message" && record["message"]["role"] == "user")
            .filter_map(|record| record["message"]["content"].as_str())
            .collect();
        assert_eq!(prompts, ["hello"], "{events:?}");
        assert_eq!(events.last().unwrap()["type"], "status");
    }

    #[test]
    fn question_notices_reannounce_reused_ids_for_a_new_incarnation_without_a_log_reset() {
        let tmp = tempdir();
        let mut view = offline_view(tmp.path());
        let mut question = Question::new(1, 1, "same-call".into(), "literal ask rule".into());
        question.call = "echo approval".into();
        let a = "A".repeat(43);
        let b = "B".repeat(43);
        let approval = |events: &[(Option<Cursor>, AuthorityEvent)], expected: &str| {
            assert_eq!(
                events.len(),
                1,
                "exactly one new approval, no stale resolution"
            );
            match &events[0].1 {
                AuthorityEvent::Approval {
                    incarnation,
                    run,
                    id,
                    tool_call_id,
                    call,
                    ..
                } => {
                    assert_eq!((incarnation.as_str(), *run, *id), (expected, 1, 1));
                    assert_eq!(tool_call_id, "same-call");
                    assert_eq!(call, "echo approval");
                }
                _ => panic!("expected the new authority's approval"),
            }
        };
        // Question tracking must work whether the document cursor has already
        // adopted B or still names A. Neither case resets the log interval.
        for cursor_already_changed in [false, true] {
            view.pending.insert((1, 1), question.clone());
            let mut reading = Reading::new(Cursor {
                incarnation: a.clone(),
                log: 1234,
                run: 1,
                live: 56,
            });
            reading.started = true;
            reading.control = Some((a.clone(), Some(1)));
            approval(&view.notices(&mut reading, &a), &a);
            assert!(view.notices(&mut reading, &a).is_empty());
            if cursor_already_changed {
                reading.cursor.incarnation = b.clone();
            }
            reading.control = Some((b.clone(), Some(1)));
            let cursor = reading.cursor.clone();
            approval(&view.notices(&mut reading, &b), &b);
            assert!(
                reading.cursor == cursor,
                "question reset must not reset log/live progress"
            );
            assert!(view.notices(&mut reading, &b).is_empty());
            view.pending.clear();
            let resolved = view.notices(&mut reading, &b);
            assert_eq!(resolved.len(), 1);
            assert!(matches!(
                &resolved[0].1,
                AuthorityEvent::Resolved { incarnation, run: 1, id: 1 } if incarnation == &b
            ));
            assert!(view.notices(&mut reading, &b).is_empty());
        }
    }

    #[test]
    fn the_view_stream_reports_an_approval_answers_it_and_ends_with_status() {
        let (_tmp, _peer, server) =
            served(vec![asks("call-1", "echo asked"), finished()], json!({}));
        let answered = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&answered);
        let events = server.view(
            || assert_eq!(server.prompt("run it").0, 200),
            |events| {
                for event in (events.iter()).filter(|event| event["type"] == "approval") {
                    // The identity travels with the call: an answer names the
                    // run it saw, never the one that happens to run now.
                    assert!(event["incarnation"].is_string(), "{event}");
                    assert!(event["run"].as_u64().is_some(), "{event}");
                    assert!(event["id"].as_u64().is_some(), "{event}");
                    if !flag.swap(true, Ordering::Relaxed) {
                        let (status, reply) = server.post("/answer", &answer(event, "allow"));
                        assert_eq!(status, 200);
                        assert_eq!(reply["ok"], true);
                    }
                }
            },
            settled,
        );
        let approval = first(&events, "approval", "the call waits");
        assert_eq!(approval["call"], "echo asked");
        assert_eq!(approval["tool_call_id"], "call-1");
        assert!(approval["why"].as_str().unwrap().contains("rule"));
        // The runtime's status is the one source of questions and their
        // resolutions: each reaches the page once per (run, id).
        let count = |kind: &str| {
            let mut seen = BTreeMap::new();
            for event in events.iter().filter(|event| event["type"] == kind) {
                let key = (event["run"].as_u64(), event["id"].as_u64());
                *seen.entry(key).or_insert(0) += 1;
            }
            seen
        };
        let asked = count("approval");
        assert_eq!(asked.len(), 1, "{events:?}");
        assert!(asked.values().all(|n| *n == 1), "{events:?}");
        assert!(count("resolved").values().all(|n| *n == 1), "{events:?}");
        // A status while it waited says a turn runs.
        assert!(
            events.iter().any(|event| event["type"] == "status"
                && event["busy"] == true
                && event["run"].as_u64().is_some()),
            "{events:?}"
        );
        // The policy record is the wire form: the rule and the child profile
        // stay in the authority.
        let policy = recorded_with(&events, "policy");
        assert_eq!(policy.len(), 1, "{events:?}");
        let policy = &policy[0]["record"];
        assert_eq!(policy["decision"], "ask");
        assert_eq!(policy["approval"], "allow_once");
        assert_eq!(policy["command"], "echo asked");
        assert!(policy.get("rule").is_none(), "{policy}");
        // What the wire carries of that record is the table's, whole, with
        // the words its call row shows: no detail, no request hash, and no
        // place in the source.
        assert_eq!(policy["why"], "no shell rule matches: ask");
        let mut keys: Vec<&str> = policy
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort();
        let wire = "approval command decision tool_call_id type why";
        assert_eq!(keys.join(" "), wire, "{policy}");
        // The older vocabulary reads the same turn: the call waited, the
        // log holds the decision, and the call's output is served by name.
        let events: Vec<Value> = events.iter().flat_map(legacy()).collect();
        let asked = first(&events, "approval", "the call waits");
        assert_eq!(asked["call"], "echo asked");
        assert!(asked["why"].as_str().unwrap().contains("rule"), "{asked}");
        assert_eq!(asked["tool_call_id"], "call-1");
        let log = server.log();
        let policy = first(&log, "policy", "the decision is in the log");
        assert_eq!(policy["decision"], "ask");
        assert_eq!(policy["approval"], "allow_once");
        assert_eq!(policy["command"], "echo asked");
        let (id, host) = (&server.id, &server.host);
        let artifact = format!("GET /s/{id}/artifact/tool-0.bin HTTP/1.1\r\nhost: {host}\r\n\r\n");
        let (status, output) = server.raw(&artifact);
        assert_eq!(status, 200);
        assert_eq!(output, Value::Null, "the output is text, not JSON");
    }

    #[test]
    fn the_authority_wire_carries_a_status_a_returned_input_and_a_failure() {
        let (_tmp, _peer, server) = entered(Vec::new());
        let id = server.initial.clone();
        let view = server.view(&id).unwrap();
        let mut state = view.lock().unwrap();
        state.connected().unwrap();
        let receipt = Receipt {
            input: 0,
            client: "browser".into(),
            id: 3,
        };
        state.returned.insert(
            7,
            Returned {
                receipt: receipt.clone(),
                text: "unsent words".into(),
                fenced: false,
                sequence: 7,
            },
        );
        // A refusal before the turn began wrote no `Done`: the status is the
        // only place a view learns it.
        state.failure = Some(Failure {
            run: 1,
            recorded: false,
            done: None,
            outcome: None,
            error: Some("RemoteTurnFailed".into()),
            diagnostic: None,
        });
        state.queued = vec![Receipt {
            input: 0,

            ..receipt.clone()
        }];
        state.warnings.push((2, "careful".into()));
        state.note("a note");
        let mut reading = Reading::new(Cursor::default());
        let events = read(&mut state, &mut reading);
        assert_eq!(events[0]["type"], "snapshot", "{events:?}");
        let returned = first(&events, "returned", "the input came back");
        assert_eq!(returned["sequence"], 7);
        assert_eq!(returned["text"], "unsent words");
        // The old wire sends the failure as a record; the authority's carries
        // it in the status, so no view mistakes it for what the log holds.
        assert_eq!(recorded_with(&events, "done").len(), 0, "{events:?}");
        assert!(
            has(
                &events,
                json!({"type": "notice", "level": "warning", "text": "careful"})
            ),
            "{events:?}"
        );
        assert!(
            has(&events, json!({"type": "notice", "text": "a note"})),
            "{events:?}"
        );
        let status = events.last().unwrap();
        assert_eq!(status["type"], "status");
        assert_eq!(status["failure"]["error"], "RemoteTurnFailed");
        assert_eq!(status["warnings"][0]["text"], "careful");
        assert_eq!(status["returned"][0]["text"], "unsent words");
        assert_eq!(status["queued"][0]["id"], 3, "{status}");
        assert!(status["queued"][0].get("text").is_none(), "{status}");
        assert!(status["queued"][0].get("queued").is_none(), "{status}");
        assert_eq!(
            status["incarnation"],
            state.client.as_ref().unwrap().incarnation
        );
        assert_eq!(
            status["end"],
            serde_json::to_value(state.status.as_ref().and_then(|s| s.seen)).unwrap()
        );
        assert_eq!(status["busy"], false);
        // Reading/serializing/socket output is not an application ACK.
        assert_eq!(state.returned.get(&7).unwrap().text, "unsent words");
        assert!(reading.recipient.is_none());
    }

    #[test]
    fn build_addressed_assets_preserve_built_bytes_content_etags_and_policy() {
        let (_tmp, server) = offline();
        let access = Access::local();
        let Access::Local { capability, .. } = &access else {
            unreachable!()
        };
        let policy = format!("content-security-policy: {}", http::APP_POLICY);
        let assets = [
            ("app.mjs", include_bytes!("../../../web/app.mjs").as_slice()),
            (
                "document.mjs",
                include_bytes!("../../../web/document.mjs").as_slice(),
            ),
            (
                "composer.mjs",
                include_bytes!("../../../web/composer.mjs").as_slice(),
            ),
            (
                "boot.mjs",
                include_bytes!("../../../web/boot.mjs").as_slice(),
            ),
            (
                "transport.mjs",
                include_bytes!("../../../web/transport.mjs").as_slice(),
            ),
            ("lh.mjs", include_bytes!("../../../web/lh.mjs").as_slice()),
            ("lh.css", include_bytes!("../../../web/lh.css").as_slice()),
            (
                "json.mjs",
                include_bytes!("../../../web/json.mjs").as_slice(),
            ),
        ];
        for (name, expected) in assets {
            let kind = match name.ends_with(".css") {
                true => "text/css; charset=utf-8",
                false => "text/javascript; charset=utf-8",
            };
            let path = format!("/assets/{}/{name}", bundle_version());
            let request = local_request("GET", &path, vec![]);
            let (status, body, head) = exchange_request(&server, &access, request);
            assert_eq!(status, 200, "{path}");
            assert_eq!(body, expected, "served bytes are built bytes: {path}");
            assert!(head.contains(&format!("content-type: {kind}")), "{head}");
            assert!(head.contains("x-content-type-options: nosniff"), "{head}");
            assert!(
                head.contains("cache-control: private, max-age=31536000, immutable"),
                "{head}"
            );
            assert!(head.contains(&policy), "{head}");
            let etag = format!("\"{}\"", lh_core::digest::hex(&file::sha256(expected)));
            assert!(
                head.lines().any(|line| line == format!("etag: {etag}")),
                "{head}"
            );
            let mut request = local_request("GET", &path, vec![]);
            request.headers.push(("if-none-match".into(), etag));
            let (status, body, _) = exchange_request(&server, &access, request);
            assert_eq!(status, 304);
            assert!(body.is_empty());
            let request = local_request("POST", &path, vec![capability.header()]);
            let (status, _, _) = exchange_request(&server, &access, request);
            assert_eq!(status, 405, "{path}");
        }
        let request = local_request(
            "GET",
            &format!("/assets/{}/lh.wasm", bundle_version()),
            vec![],
        );
        let (status, body, head) = exchange_request(&server, &access, request);
        match wasm_asset() {
            Some(wasm) => {
                assert_eq!(status, 200);
                assert!(head.contains("content-type: application/wasm"), "{head}");
                assert_eq!(body, wasm);
            }
            None => {
                assert_eq!(status, 501, "{head}");
                assert!(
                    head.contains("content-type: text/plain; charset=utf-8"),
                    "{head}"
                );
                assert_eq!(body, WASM_ABSENT.as_bytes());
                assert_eq!(
                    body.iter().filter(|byte| **byte == b'\n').count(),
                    1,
                    "one line, not a page"
                );
            }
        }
        assert!(head.contains(&policy), "{head}");
        // Never a session action: no route reads one as an id or an action.
        for name in assets.map(|(name, _)| name).into_iter().chain(["lh.wasm"]) {
            let path = &format!("/{name}");
            assert_eq!(selected(path).unwrap_err().name(), "NotFound", "{path}");
            let versioned = format!("/assets/{}{path}", bundle_version());
            assert!(
                public_page(&local_request("GET", &versioned, vec![])),
                "{versioned}"
            );
            assert!(
                !public_page(&local_request("GET", path, vec![])),
                "unversioned compatibility route removed: {path}"
            );
        }
        // A file the bundle does not name is not a file this serves.
        for path in ["/lh.js", "/lh.wasm.map", "/serve/lh.mjs"] {
            let request = local_request("GET", path, vec![]);
            let (status, _, _) = exchange_request(&server, &access, request);
            assert!(
                status == 400 || status == 401 || status == 404,
                "{path}: {status}"
            );
        }
        // No request here admitted a view or attached a runtime.
        assert!(
            server
                .views
                .lock()
                .unwrap()
                .entries
                .values()
                .all(|(view, _)| view.lock().unwrap().client.is_none())
        );
    }

    #[test]
    fn public_root_shell_never_resolves_an_evicted_session_or_changes_the_cache() {
        use lh_host::session::physical::measured::{Counts, Observer};

        for existing in [false, true] {
            let (tmp, mut server) = offline();
            server.start = |_, _| Err(Error::new("RuntimeStopping"));
            for _ in 0..VIEW_LIMIT {
                server.reserve(None, None).unwrap();
            }
            if existing {
                file::create_dir(&server.initial_path).unwrap();
                std::fs::write(
                    server.initial_path.join(session::LOG),
                    format!("{}\n{}",
                        serde_json::json!({"type":"session","version":lh_host::session::VERSION,"shell":["/bin/sh","-c"],"created_ms":1}),
                        concat!(
                        "{\"type\":\"frame\",\"endpoint\":\"http://127.0.0.1:1\",\"wire\":\"chat_completions\",\"model\":\"fixture\",\"instructions\":\"private\",\"tools\":[]}\n",
                        "{\"type\":\"settings\",\"profile\":\"fixture\"}\n"
                        ),
                    ),
                )
                .unwrap();
            }
            // Loading the config or starting the authority is forbidden here,
            // even if the initial session is no longer a cached adapter.
            std::fs::write(&server.config_path, b"{not configuration").unwrap();
            let cached = || {
                let views = server.views.lock().unwrap();
                (
                    views.used,
                    views.entries.keys().cloned().collect::<Vec<_>>(),
                )
            };
            let before = cached();
            assert_eq!(before.1.len(), VIEW_LIMIT);
            assert!(!before.1.contains(&server.initial));
            let files = || {
                std::fs::read_dir(tmp.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<std::collections::BTreeSet<_>>()
            };
            let before_files = files();
            let observed = Observer::new(tmp.path());
            let access = Access::local();
            for authorization in [vec![], vec!["Bearer invalid".into()]] {
                let public = authorization.is_empty();
                let mut request = local_request("GET", "/", authorization);
                request.headers.retain(|(name, _)| name != "origin");
                let (status, bytes, _) = exchange_request(&server, &access, request);
                assert_eq!(status, if public { 200 } else { 401 });
                if public {
                    let shell = String::from_utf8(bytes).unwrap();
                    assert!(shell.contains(&format!(
                        "name=\"lh-session\" content=\"{}\"",
                        server.initial
                    )));
                    assert!(shell.contains(&format!("/assets/{}/boot.mjs", bundle_version())));
                }
                assert_eq!(cached(), before, "a public/refused root changed the cache");
                assert_eq!(files(), before_files, "a root request created state files");
                assert_eq!(observed.counts(), Counts::default());
            }
        }
    }

    #[test]
    fn authorized_bootstrap_restores_only_the_known_evicted_startup_reservation() {
        let (_tmp, mut server) = offline();
        server.start = |_, _| Err(Error::new("RuntimeStopping"));
        for _ in 0..VIEW_LIMIT {
            server.reserve(None, None).unwrap();
        }
        assert!(!server.initial_path.exists());
        assert!(
            !server
                .views
                .lock()
                .unwrap()
                .entries
                .contains_key(&server.initial)
        );
        let before = server.views.lock().unwrap().used;
        let proxy = Access::proxy("https://phone.example").unwrap();
        let (status, _, _) = exchange(&server, &proxy, "GET", "/", None);
        assert_eq!(status, 200);
        assert_eq!(
            server.views.lock().unwrap().used,
            before,
            "proxy shell is inert too"
        );

        let access = Access::local();
        let Access::Local { capability, .. } = &access else {
            unreachable!()
        };
        let request = local_request("GET", "/", vec![capability.header()]);
        let (status, bytes, head) = exchange_request(&server, &access, request);
        assert_eq!(status, 200, "{head}");
        let reply: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reply, json!({"navigate": page(&server.initial)}));
        let views = server.views.lock().unwrap();
        assert_eq!(views.entries.len(), VIEW_LIMIT);
        let restored = views.entries[&server.initial].0.lock().unwrap();
        assert_eq!(restored.path, server.initial_path);
        assert!(
            restored.client.is_none(),
            "restoring a reservation is still lazy"
        );
        assert!(!server.initial_path.exists());
        drop(restored);
        drop(views);
        assert!(server.view("never-reserved").is_err());
    }

    #[test]
    fn the_app_page_is_public_and_admits_only_the_assets_it_loads() {
        // The exact policy, so a change to what may run is a changed test.
        assert_eq!(
            http::APP_POLICY,
            "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; \
             style-src 'self'; connect-src 'self'; worker-src 'none'; \
             frame-ancestors 'none'; object-src 'none'; base-uri 'none'; \
             form-action 'none'"
        );
        let (_tmp, server) = offline();
        let access = Access::local();
        let Access::Local { capability, .. } = &access else {
            unreachable!()
        };
        let used = server.views.lock().unwrap().used;
        for id in [server.initial.clone(), "invented".into()] {
            let request = local_request("GET", &format!("/s/{id}/{APP_PAGE}"), vec![]);
            let (status, body, head) = exchange_request(&server, &access, request);
            assert_eq!(status, 200, "{head}");
            let page = String::from_utf8(body).unwrap();
            // One policy, and it is the bundle's.
            assert_eq!(
                head.matches("content-security-policy:").count(),
                1,
                "{head}"
            );
            assert!(
                head.lines()
                    .any(|line| line == format!("content-security-policy: {}", http::APP_POLICY)),
                "{head}"
            );
            assert!(head.contains("cache-control: no-store"), "{head}");
            assert!(head.contains("x-content-type-options: nosniff"), "{head}");
            // No inline script and no inline style: 'self' admits the files,
            // and a hash admits nothing.
            assert!(!page.contains("script-src 'sha256-"), "{page}");
            assert!(!page.contains("onclick"), "{page}");
            assert!(!page.contains("<script>"), "{page}");
            // A local listener hands the tab a capability.
            let local = "name=\"lh-access\" content=\"capability\"";
            assert!(page.contains(local), "{page}");
            // Every file the page names is served, admitted by the policy's
            // own origin, and never under a session.
            let assets: Vec<&str> = (page.split(['"', ' ', '>']))
                .filter(|word| word.starts_with('/'))
                .collect();
            assert!(
                assets.contains(&format!("/assets/{}/app.mjs", bundle_version()).as_str())
                    && assets.contains(&format!("/assets/{}/lh.css", bundle_version()).as_str()),
                "{page}"
            );
            assert!(
                head.contains("script-src 'self' 'wasm-unsafe-eval'")
                    && head.contains("style-src 'self'")
                    && head.contains("connect-src 'self'"),
                "{head}"
            );
            for asset in assets {
                assert!(is_asset(asset), "{asset} is not one of the bundle's files");
                let request = local_request("GET", asset, vec![]);
                let (status, _, head) = exchange_request(&server, &access, request);
                assert!(status == 200 || status == 501, "{asset}: {status}");
                assert!(head.contains("content-type: "), "{head}");
            }
        }
        // A proxy leaves authorization to itself.
        let proxy = Access::proxy("https://lh.example").expect("a proxy origin");
        let request = http::Request {
            method: "GET".into(),
            target: format!("/s/{}/{APP_PAGE}", server.initial),
            headers: vec![
                ("host".into(), "lh.example".into()),
                ("origin".into(), "https://lh.example".into()),
            ],
            body: Vec::new(),
        };
        let (status, body, _) = exchange_request(&server, &proxy, request);
        assert_eq!(status, 200);
        let page = String::from_utf8(body).unwrap();
        assert!(
            page.contains("name=\"lh-access\" content=\"proxy\""),
            "{page}"
        );
        assert!(!page.contains("content=\"capability\""), "{page}");
        // A public shell admits no view, and the page never reads as an action.
        assert_eq!(server.views.lock().unwrap().used, used);
        let page = format!("/s/{}/{APP_PAGE}", server.initial);
        let (id, action) = selected(&page).unwrap();
        assert_eq!((id, action), (server.initial.as_str(), APP_PAGE));
        let request = local_request("POST", &page, vec![capability.header()]);
        let (status, _, _) = exchange_request(&server, &access, request);
        assert_eq!(status, 405);
    }

    /// The head of a stream, read to its blank line and no further: the
    /// stream itself never ends.
    fn stream_head(server: &Server, action: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        stream.set_read_timeout(Some(HANG)).unwrap();
        stream
            .write_all(
                format!(
                    "GET /s/{}/{} HTTP/1.1\r\nhost: {}\r\nauthorization: {}\r\n\r\n",
                    server.id, action, server.host, server.authorization
                )
                .as_bytes(),
            )
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0, "{head}");
            let end = line == "\r\n";
            head.push_str(&line);
            if end {
                return head;
            }
        }
    }

    #[test]
    fn post_head_runtime_disconnect_closes_sse_without_a_second_http_response() {
        let (_tmp, server) = offline();
        let access = Access::local();
        let Access::Local { capability, .. } = &access else {
            unreachable!()
        };
        let mut request = local_request(
            "GET",
            &format!("/s/{}/view", server.initial),
            vec![capability.header()],
        );
        request.body.clear();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(HANG)).unwrap();
        let (stream, _) = listener.accept().unwrap();
        stream.set_write_timeout(Some(HANG)).unwrap();
        drop(listener);
        struct Shutdown<'a>(&'a Serve);
        impl Drop for Shutdown<'_> {
            fn drop(&mut self) {
                self.0.shutdown();
            }
        }
        const WIRE_LIMIT: u64 = 64 * 1024;
        let (wire, result) = thread::scope(|scope| {
            let worker = scope.spawn(|| route(&server, &access, request, Stream::Tcp(stream)));
            // On assertion/read failure, close the client and wake the route
            // before the scope joins its worker.
            let _shutdown = Shutdown(&server);
            let mut reader = BufReader::new(client).take(WIRE_LIMIT + 1);
            let mut wire = Vec::new();
            loop {
                let start = wire.len();
                assert_ne!(
                    reader.read_until(b'\n', &mut wire).unwrap(),
                    0,
                    "stream ended before its HTTP head"
                );
                assert!(
                    wire.len() as u64 <= WIRE_LIMIT,
                    "SSE head exceeded capture bound"
                );
                if &wire[start..] == b"\r\n" {
                    break;
                }
            }
            let head = std::str::from_utf8(&wire).unwrap();
            assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
            assert!(
                head.contains("content-type: text/event-stream\r\n"),
                "{head}"
            );
            // The real flushed head precedes the failure. Keep both peer halves
            // open so an erroneous second response would still be writable.
            server.shutdown();
            // Preserve any body bytes already prefetched with the head.
            reader.read_to_end(&mut wire).unwrap();
            drop(reader);
            assert!(
                wire.len() as u64 <= WIRE_LIMIT,
                "SSE wire exceeded capture bound"
            );
            (wire, worker.join().unwrap())
        });
        let wire = String::from_utf8(wire).unwrap();
        let (_, body) = wire.split_once("\r\n\r\n").unwrap();
        assert_eq!(wire.matches("HTTP/1.1 ").count(), 1, "{wire}");
        assert_eq!(wire.matches("\r\n\r\n").count(), 1, "{wire}");
        assert!(!body.contains("HTTP/"), "{wire}");
        assert!(!body.contains("content-type: application/json"), "{wire}");
        assert!(
            !body.contains(r#"{"error":"RuntimeDisconnected"}"#),
            "{wire}"
        );
        // Prove the application error reached route, not a graceful peer close.
        assert_eq!(result.unwrap_err().name(), Error::RUNTIME_DISCONNECTED);
    }

    #[test]
    fn browser_choices_reject_private_and_host_only_operations_before_lookup() {
        let (tmp, server) = offline();
        let used = server.views.lock().unwrap().used;
        for name in ["frame", "messages", "profile", "shell", "q", "unknown"] {
            let (status, failure, _) = exchange(
                &server,
                &Access::local(),
                "POST",
                &format!("/s/{}/pick", server.initial),
                Some(json!({"name":name,"argument":""})),
            );
            assert_eq!(status, 400);
            assert_eq!(failure["error"], "UnsupportedCommand");
            assert_eq!(server.views.lock().unwrap().used, used);
        }
        assert!(!lh_host::client::socket_path(tmp.path()).unwrap().exists());
    }
}

// Exercise the actual build-script selection without spawning Cargo or mutating
// process environment. These cases run with the existing lh-serve lib target.
#[cfg(test)]
#[path = "../build.rs"]
mod asset_build;
