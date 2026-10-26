//! Length-prefixed JSON over a private Unix socket. Connections are commands,
//! not event push queues: slow views never participate in engine callbacks.
use super::{Action, Command, Reply, owner::Session, registry::Registry};
use crate::{
    clock::Clock,
    error::{Error, Fact, Result},
    file::{self, Directory, Open},
    json,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{FileTypeExt, MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const PROTOCOL: u32 = 4;
const FRAME: usize = 8 * 1024 * 1024;
const CLIENTS: usize = 64;
#[cfg(test)]
const SESSIONS: usize = 32;
const RECEIPTS: usize = 128;
/// A command's own name for itself: 16 random bytes that a retry reuses, so
/// the authority answers the command once even across a reconnect.
const KEY: usize = 16;
const WAIT: Duration = Duration::from_secs(3);
const STARTS: usize = 3;
const POLL: Duration = Duration::from_millis(20);
const SHUTDOWN: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    path: Vec<u8>,
    digest: [u8; 32],
}
impl Identity {
    fn current() -> Result<Self> {
        static CURRENT: OnceLock<Identity> = OnceLock::new();
        if let Some(identity) = CURRENT.get() {
            return Ok(identity.clone());
        }
        let path = std::env::current_exe()?;
        let mut executable = File::open(&path)?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        let mut total = 0usize;
        let mut bytes = [0; 64 * 1024];
        loop {
            let count = executable.read(&mut bytes)?;
            if count == 0 {
                break;
            }
            total += count;
            if total > 128 * 1024 * 1024 {
                return Err(Error::new("RuntimeExecutableLimit"));
            }
            hash.update(&bytes[..count]);
        }
        let identity = Self {
            path: path.as_os_str().as_bytes().into(),
            digest: hash.finish().as_ref().try_into().expect("SHA256"),
        };
        let _ = CURRENT.set(identity.clone());
        Ok(identity)
    }
    /// One runtime name per build. A newer build therefore starts beside an
    /// older one that still holds views, instead of being refused by it.
    fn tag(&self) -> String {
        self.digest[..6]
            .iter()
            .fold(String::new(), |mut tag, byte| {
                tag.push(char::from_digit(u32::from(byte >> 4), 16).expect("hex"));
                tag.push(char::from_digit(u32::from(byte & 0xf), 16).expect("hex"));
                tag
            })
    }
    fn socket_name(&self) -> String {
        format!("runtime-{}.sock", self.tag())
    }
    fn lock_name(&self) -> String {
        format!("runtime-{}.lock", self.tag())
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Greeting {
    protocol: u32,
    executable: Identity,
    incarnation: String,
}
/// Capacity is reported before the client sends its greeting. This lets an
/// overflow connection receive its refusal even if the server closes at once,
/// without consuming unverified input or exposing executable provenance.
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "status",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum GreetingReply {
    Continue,
    Ready(Greeting),
    Refused(String),
}
fn greeting_reply(stream: &mut UnixStream) -> Result<GreetingReply> {
    match read(stream, &Clock::default())? {
        GreetingReply::Refused(name) => Err(remote_error(name)),
        reply => Ok(reply),
    }
}
/// One small nonblocking write, no worker, wait, peer read or identity data.
/// New streams have an empty send buffer; any write failure simply closes.
fn refuse_client(mut stream: UnixStream) {
    const BODY: &[u8] = br#"{"status":"refused","value":"RuntimeClientLimit"}"#;
    let mut frame = [0u8; 4 + BODY.len()];
    frame[..4].copy_from_slice(&(BODY.len() as u32).to_be_bytes());
    frame[4..].copy_from_slice(BODY);
    if stream.set_nonblocking(true).is_ok() {
        let _ = stream.write(&frame);
    }
}
fn matches(greeting: &Greeting, executable: &Identity) -> Result<()> {
    if greeting.protocol != PROTOCOL {
        return Err(Error::new("RuntimeProtocol"));
    }
    // Paths remain provenance, not executable identity: a symlinked launch
    // of the same bytes must attach to the same authority.
    if greeting.executable.digest != executable.digest {
        return Err(Error::new("RuntimeIdentity"));
    }
    Ok(())
}

pub(super) struct Connection {
    stream: UnixStream,
    pub incarnation: String,
    id: u64,
    broken: bool,
    pub run: Option<u64>,
    // Applied delivery cursor, never advanced by a snapshot.
    pub returned: u64,
    pub offered: u64,
    /// The last warning taken from this authority's memory.
    pub warnings: u64,
    /// The last completion this connection reported, advanced by the test
    /// shim that stands in for a view reading `Done` from the log.
    #[cfg_attr(not(test), allow(dead_code))]
    pub finished: u64,
    pub claim: bool,
}
impl Connection {
    pub fn call(&mut self, action: Action) -> Result<Reply> {
        let mut key = [0u8; KEY];
        file::fill(&mut key)?;
        self.call_keyed(key, action)
    }
    /// Send `action` under `key`, the command's own name for itself. A caller
    /// that lost the reply to a broken connection sends the same key again and
    /// reads the receipt it was owed; a fresh key asks the session again.
    pub fn call_keyed(&mut self, key: [u8; KEY], action: Action) -> Result<Reply> {
        if self.broken {
            return Err(Error::new("RuntimeDisconnected"));
        }
        let id = self
            .id
            .checked_add(1)
            .ok_or(Error::new("RuntimeReceiptLimit"))?;
        let bytes = json::encode(
            &Command {
                incarnation: self.incarnation.clone(),
                id,
                key: key.to_vec(),
                action,
            },
            FRAME,
        )?;
        self.id = id;
        // From the first attempted write onwards, failure says nothing about
        // whether the command was admitted. Never reconnect/resubmit here.
        let mut exchange = || -> Result<Reply> {
            write(&mut self.stream, &bytes)?;
            read(&mut self.stream, &Clock::default())
        };
        let reply = match exchange() {
            Ok(reply) => reply,
            Err(_) => {
                self.broken = true;
                return Err(Error::new("RuntimeAmbiguous"));
            }
        };
        match reply {
            Reply::Failed(name) => Err(remote_error(name)),
            reply => Ok(reply),
        }
    }
}
fn remote_error(name: String) -> Error {
    // Static engine names stay static; unknown future names are data, not
    // leaked strings masquerading as &'static str.
    let known = match name.as_str() {
        "InvalidPrompt" => Some("InvalidPrompt"),
        "QueueFull" => Some("QueueFull"),
        "SessionBusy" => Some("SessionBusy"),
        "SessionChanged" => Some("SessionChanged"),
        "RuntimeChanged" => Some("RuntimeChanged"),
        "RuntimeStopping" => Some("RuntimeStopping"),
        "RuntimeReturnedPending" => Some("RuntimeReturnedPending"),
        "RuntimeResourceLimit" => Some("RuntimeResourceLimit"),
        "RuntimeSessionLimit" => Some("RuntimeSessionLimit"),
        "RuntimeClientLimit" => Some("RuntimeClientLimit"),
        "RuntimeIdentity" => Some("RuntimeIdentity"),
        "RuntimeProtocol" => Some("RuntimeProtocol"),
        "RuntimeQuestionLimit" => Some("RuntimeQuestionLimit"),
        "RuntimeCursor" => Some("RuntimeCursor"),
        "RuntimeEnvironmentLimit" => Some("RuntimeEnvironmentLimit"),
        "RuntimeIncarnation" => Some("RuntimeIncarnation"),
        "RuntimeReceiptExpired" => Some("RuntimeReceiptExpired"),
        "RuntimeReceiptConflict" => Some("RuntimeReceiptConflict"),
        "RuntimeInterrupted" => Some("RuntimeInterrupted"),
        "InvalidSettings" => Some("InvalidSettings"),
        _ => None,
    };
    if let Some(name) = known {
        return Error::new(name);
    }
    if name.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        Error::new("RuntimeRejected").with(Fact::Reason(name))
    } else {
        Error::new("RuntimeProtocol")
    }
}

pub fn sessions(path: &Path) -> Result<PathBuf> {
    file::create_dir(path)?;
    let path = fs::canonicalize(path)?;
    Directory::open(&path)?;
    Ok(path)
}
/// Resolve all existing ancestors, including symlink aliases, without
/// creating a session or taking its log lock while a view is idle.
pub fn canonical(path: &Path) -> Result<PathBuf> {
    let absolute = file::absolute(path)?;
    let mut ancestor = absolute.as_path();
    let mut rest = Vec::new();
    loop {
        match fs::canonicalize(ancestor) {
            Ok(mut path) => {
                for part in rest.iter().rev() {
                    path.push(part);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                rest.push(
                    ancestor
                        .file_name()
                        .ok_or(Error::new("InvalidPath"))?
                        .to_owned(),
                );
                ancestor = ancestor.parent().ok_or(Error::new("InvalidPath"))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}
fn socket(root: &Path, identity: &Identity) -> Result<PathBuf> {
    let path = root.join(identity.socket_name());
    // sockaddr_un.sun_path has 104 bytes on macOS, including its terminator.
    // Reject explicitly, rather than letting bind truncate/alias a pathname.
    if path.as_os_str().as_bytes().len() >= 104 {
        return Err(Error::new("RuntimeSocketPathLimit"));
    }
    Ok(path)
}
/// The socket this build uses under `root`, for tests that assert leftovers.
#[cfg(test)]
pub(crate) fn socket_path(root: &Path) -> Result<PathBuf> {
    socket(root, &Identity::current()?)
}
#[cfg(test)]
fn lock_name() -> String {
    Identity::current().expect("identity").lock_name()
}
fn check_socket(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    // SAFETY: geteuid has no parameters or memory effects.
    let uid = unsafe { libc::geteuid() };
    if !meta.file_type().is_socket() || meta.uid() != uid {
        return Err(Error::new("UnsafePermissions"));
    }
    if meta.mode() & 0o7777 != 0o600 {
        // bind creates the reserved owned name before the authority chmods
        // it. The private parent protects that short window; do not connect
        // until600, and retry discovery under the existing lock/attempt bound.
        return Err(Error::new("RuntimeStarting"));
    }
    Ok(meta)
}
fn stale_socket(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)?;
    // The held private root and flock make this reserved name ours to
    // recover. A crash between bind and chmod can leave an owned socket with
    // its creation mode; never remove a link, regular file or another UID's.
    // SAFETY: geteuid has no parameters or memory effects.
    let uid = unsafe { libc::geteuid() };
    if !meta.file_type().is_socket() || meta.uid() != uid {
        return Err(Error::new("UnsafePermissions"));
    }
    Ok(meta)
}
fn peer(stream: &UnixStream) -> Result<()> {
    #[cfg(target_os = "linux")]
    let uid = {
        // SAFETY: ucred is a plain C integer structure; zero is valid.
        let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of_val(&credentials) as libc::socklen_t;
        // SAFETY: valid socket, writable correctly sized credentials/length.
        let status = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut credentials as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        if status != 0 || len as usize != std::mem::size_of_val(&credentials) {
            return Err(Error::new("RuntimePeer"));
        }
        credentials.uid
    };
    #[cfg(target_os = "macos")]
    let uid = {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: valid socket and writable uid/gid values.
        if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
            return Err(Error::new("RuntimePeer"));
        }
        uid
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return Err(Error::new("RuntimePeerUnsupported"));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // SAFETY: geteuid has no parameters or memory effects.
        if uid != unsafe { libc::geteuid() } {
            return Err(Error::new("RuntimePeer"));
        }
        Ok(())
    }
}

// Local connect also has a deadline: a full Unix-listener backlog must not
// leave an attaching view stuck in a blocking connect syscall indefinitely.
fn connect_socket(path: &Path) -> Result<UnixStream> {
    #[cfg(target_os = "linux")]
    let flags = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::SOCK_STREAM;
    // SAFETY: socket returns a fresh descriptor and takes no pointers.
    let fd = unsafe { libc::socket(libc::AF_UNIX, flags, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: socket succeeded; this is its sole owning Rust wrapper.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: fcntl changes only this valid socket's descriptor flags.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    stream.set_nonblocking(true)?;
    // SAFETY: sockaddr_un is a plain C address structure; all-zero is valid
    // initialization before setting the family, path and platform length.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= address.sun_path.len() || bytes.contains(&0) {
        return Err(Error::new("RuntimeSocketPathLimit"));
    }
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    // SAFETY: correctly initialized AF_UNIX address and exact in-bounds size.
    let status =
        unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) };
    if status != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error.into());
        }
        let clock = Clock::default();
        let end = clock.now() + WAIT;
        loop {
            let remaining = end.saturating_duration_since(clock.now());
            if remaining.is_zero() {
                return Err(Error::new("Timeout"));
            }
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: one initialized writable pollfd, bounded millisecond wait.
            let status =
                unsafe { libc::poll(&mut poll, 1, remaining.as_millis().max(1) as libc::c_int) };
            if status < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error.into());
            }
            if status == 0 {
                return Err(Error::new("Timeout"));
            }
            let mut error: libc::c_int = 0;
            let mut length = std::mem::size_of_val(&error) as libc::socklen_t;
            // SAFETY: valid socket and correctly sized writable integer/length.
            if unsafe {
                libc::getsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&mut error as *mut libc::c_int).cast(),
                    &mut length,
                )
            } != 0
            {
                return Err(io::Error::last_os_error().into());
            }
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error).into());
            }
            break;
        }
    }
    stream.set_nonblocking(false)?;
    Ok(stream)
}

pub fn connect(root: &Path, clock: &Clock) -> Result<Connection> {
    Directory::open(root)?;
    let identity = Identity::current()?;
    let path = socket(root, &identity)?;
    let mut launched: Option<Arc<AtomicBool>> = None;
    let mut attempts = 0;
    for _ in 0..250 {
        let connected = (|| -> Result<Connection> {
            check_socket(&path)?;
            let mut stream = connect_socket(&path)?;
            stream.set_nonblocking(false)?;
            peer(&stream)?;
            if !matches!(greeting_reply(&mut stream)?, GreetingReply::Continue) {
                return Err(Error::new("RuntimeProtocol"));
            }
            write(
                &mut stream,
                &json::encode(
                    &Greeting {
                        protocol: PROTOCOL,
                        executable: identity.clone(),
                        incarnation: String::new(),
                    },
                    4096,
                )?,
            )?;
            let GreetingReply::Ready(greeting) = greeting_reply(&mut stream)? else {
                return Err(Error::new("RuntimeProtocol"));
            };
            matches(&greeting, &identity)?;
            if !valid_incarnation(&greeting.incarnation) {
                return Err(Error::new("RuntimeProtocol"));
            }
            Ok(Connection {
                warnings: 0,
                finished: 0,
                stream,
                incarnation: greeting.incarnation,
                id: 0,
                broken: false,
                run: None,
                returned: 0,
                offered: 0,
                claim: true,
            })
        })();
        match connected {
            Ok(connection) => return Ok(connection),
            // Discovery/handshake precedes every command. Retry an exiting
            // authority, never an action with an uncertain acceptance result.
            Err(error) if retry_startup(&error) => {
                if startup_available(root, &identity, launched.as_deref(), attempts)? {
                    launched = Some(spawn(root, clock.clone())?);
                    attempts += 1;
                }
            }
            Err(error) => return Err(startup_error(error)),
        }
        thread::park_timeout(POLL);
    }
    Err(Error::new("RuntimeStartup"))
}
fn startup_error(error: Error) -> Error {
    if matches!(error.name(), "RuntimeProtocol" | "RuntimeIdentity") {
        error.with(Fact::Detail("next", "the runtime named for this build answers as another executable; finish or cancel its work and close its views, or wait for it to exit, then retry; do not delete sockets or locks".into()))
    } else {
        error
    }
}
fn retry_startup(error: &Error) -> bool {
    matches!(
        error.name(),
        "FileNotFound" | "RuntimeEof" | "BrokenPipe" | "RuntimeStarting"
    ) || [libc::ECONNREFUSED, libc::ECONNRESET]
        .iter()
        .any(|code| error.facts().contains(&Fact::Os(*code)))
}
fn startup_available(
    root: &Path,
    identity: &Identity,
    previous: Option<&AtomicBool>,
    attempts: usize,
) -> Result<bool> {
    if attempts >= STARTS || previous.is_some_and(|exited| !exited.load(Ordering::Acquire)) {
        return Ok(false);
    }
    // A previous local child must have exited AND no authority may still
    // hold the lock. A competing starter can still win after this probe;
    // the existing flock arbitration makes that harmless.
    let directory = Directory::open(root)?;
    let held = directory.file(&identity.lock_name(), Open::Either)?;
    let free = file::lock(&held)?;
    if free {
        file::unlock(&held);
    }
    Ok(free)
}
/// Only async-signal-safe setsid runs between fork and exec. Setting only
/// a process group would still leave the runtime in the terminal's session.
fn detached(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: the child closure calls only POSIX setsid and constructs a raw
    // OS error on failure; it takes no locks and accesses no shared Rust state.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
#[cfg(not(test))]
fn spawn(root: &Path, _clock: Clock) -> Result<Arc<AtomicBool>> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("__runtime")
        .arg("--root")
        .arg(root)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detached(&mut command);
    let mut child = command.spawn()?;
    let exited = Arc::new(AtomicBool::new(false));
    let done = exited.clone();
    // Reap our child when it exits, without tying authority lifetime to a
    // view. Startup losers also get reaped; there is no service supervisor.
    thread::Builder::new()
        .name("runtime-child".into())
        .spawn(move || {
            if child.wait().is_ok() {
                done.store(true, Ordering::Release);
            }
        })?;
    Ok(exited)
}
#[cfg(test)]
fn spawn(root: &Path, clock: Clock) -> Result<Arc<AtomicBool>> {
    let root = root.to_owned();
    let exited = Arc::new(AtomicBool::new(false));
    let done = exited.clone();
    thread::Builder::new()
        .name("runtime-test".into())
        .spawn(move || {
            let _ = serve(&root, None, clock);
            done.store(true, Ordering::Release);
        })?;
    Ok(exited)
}
fn valid_incarnation(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

struct Shared {
    root: PathBuf,
    registry: Arc<Registry>,
    transports: AtomicUsize,
    next_transport: AtomicU64,
    connections: Mutex<BTreeMap<u64, UnixStream>>,
    /// Answered commands, whole: a retry on any connection reads its receipt.
    receipts: Mutex<Receipts>,
    stopping: AtomicBool,
    attached: AtomicBool,
}
struct Transport {
    shared: Arc<Shared>,
    id: u64,
}
impl Transport {
    fn track(&self, stream: &UnixStream) -> Result<()> {
        self.shared
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.id, stream.try_clone()?);
        Ok(())
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        self.shared
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
        self.shared.transports.fetch_sub(1, Ordering::AcqRel);
    }
}
struct View {
    session: Arc<Session>,
    client: String,
}
impl Drop for View {
    fn drop(&mut self) {
        self.session.detach(&self.client);
    }
}
impl Shared {
    fn reserve(self: &Arc<Self>) -> Option<Transport> {
        self.transports
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < CLIENTS).then_some(count + 1)
            })
            .ok()?;
        let id = match self
            .next_transport
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        {
            Ok(id) => id,
            Err(_) => {
                self.transports.fetch_sub(1, Ordering::AcqRel);
                return None;
            }
        };
        Some(Transport {
            shared: self.clone(),
            id,
        })
    }
    fn close_connections(&self) {
        for stream in self
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
    fn attach(
        self: &Arc<Self>,
        path: PathBuf,
        sessions: PathBuf,
        client: &str,
        name: Option<String>,
    ) -> Result<View> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(Error::new("RuntimeStopping"));
        }
        let path = canonical(&path)?;
        let sessions = canonical(&sessions)?;
        if sessions.parent() != Some(self.root.as_path()) {
            return Err(Error::new("RuntimeRoot"));
        }
        let session = self.registry.session(&path)?;
        session.attach(client, name)?;
        self.attached.store(true, Ordering::Release);
        Ok(View {
            session,
            client: client.into(),
        })
    }
}
struct SocketGuard {
    directory: Directory,
    held: File,
    name: String,
    dev: u64,
    ino: u64,
}
impl SocketGuard {
    fn remove_socket(&self) {
        let path = self.directory.path().join(&self.name);
        if fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.dev() == self.dev && meta.ino() == self.ino)
        {
            let _ = self.directory.remove(&self.name);
        }
    }
}
impl Drop for SocketGuard {
    fn drop(&mut self) {
        self.remove_socket();
        file::unlock(&self.held);
    }
}

#[cfg(test)]
pub(super) fn serve(root: &Path, ready: Option<mpsc::SyncSender<()>>, clock: Clock) -> Result<()> {
    serve_until(root, ready, clock, &crate::cancel::Flag::new(false))
}
pub(super) fn serve_signalled(
    root: &Path,
    clock: Clock,
    interrupted: &crate::cancel::Flag,
) -> Result<()> {
    serve_until(root, None, clock, interrupted)
}
fn serve_until(
    root: &Path,
    ready: Option<mpsc::SyncSender<()>>,
    clock: Clock,
    interrupted: &crate::cancel::Flag,
) -> Result<()> {
    let root = canonical(root)?;
    let registry = Registry::new(Some(root.join("sessions")), clock, true)?;
    serve_with_registry(&root, ready, interrupted, Clock::default(), registry)
}
fn serve_with_registry(
    root: &Path,
    ready: Option<mpsc::SyncSender<()>>,
    interrupted: &crate::cancel::Flag,
    lifecycle: Clock,
    registry: Arc<Registry>,
) -> Result<()> {
    let root = canonical(root)?;
    let directory = Directory::open(&root)?;
    let identity = Identity::current()?;
    let name = identity.socket_name();
    let path = socket(&root, &identity)?;
    let held = directory.file(&identity.lock_name(), Open::Either)?;
    if !file::lock(&held)? {
        return Ok(());
    }
    match stale_socket(&path) {
        Ok(_) => directory.remove(&name)?,
        Err(error) if error.name() == "FileNotFound" => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(&path)?;
    let meta = stale_socket(&path)?;
    let guard = SocketGuard {
        directory,
        held,
        name,
        dev: meta.dev(),
        ino: meta.ino(),
    };
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    check_socket(&path)?;
    listener.set_nonblocking(true)?;
    let incarnation = registry.incarnation().to_owned();
    let shared = Arc::new(Shared {
        root: root.clone(),
        registry,
        transports: AtomicUsize::new(0),
        next_transport: AtomicU64::new(0),
        connections: Mutex::new(BTreeMap::new()),
        receipts: Mutex::new(Receipts::default()),
        stopping: AtomicBool::new(false),
        attached: AtomicBool::new(false),
    });
    if let Some(ready) = ready {
        let _ = ready.send(());
    }
    let startup = lifecycle;
    let began = startup.now();
    let mut stopping = None;
    let mut cleanup = Vec::new();
    let mut cleanup_failed = false;
    loop {
        if interrupted.load(Ordering::Acquire) && stopping.is_none() {
            shared.stopping.store(true, Ordering::Release);
            stopping = Some(startup.now() + SHUTDOWN);
            shared.registry.interrupt();
            let sessions = shared.registry.snapshot();
            // Waiting for work to stop or reaping MCP can wait on trusted
            // host/kernel code. Keep it off the bounded authority loop.
            // At most SESSIONS cleanup workers exist, and authority stays held.
            for session in sessions {
                match thread::Builder::new()
                    .name("runtime-stop".into())
                    .spawn(move || session.shutdown())
                {
                    Ok(join) => cleanup.push(join),
                    Err(_) => cleanup_failed = true,
                }
            }
        }
        // Bound accepts per pass so flooding transports cannot starve reaping.
        for _ in 0..if stopping.is_some() { 0 } else { CLIENTS } {
            let (stream, _) = match listener.accept() {
                Ok(accepted) => accepted,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                // Resource exhaustion must not release the authority lock
                // while accepted work still runs. Retry after maintenance.
                Err(_) => break,
            };
            let Some(transport) = shared.reserve() else {
                refuse_client(stream);
                continue;
            };
            if transport.track(&stream).is_err() {
                continue;
            }
            let identity = identity.clone();
            let incarnation = incarnation.clone();
            let _ = thread::Builder::new()
                .name("runtime-view".into())
                .spawn(move || {
                    let _ = handle(stream, &identity, &incarnation, &transport.shared);
                    drop(transport);
                });
        }
        if let Some(end) = stopping {
            if cleanup.iter().all(thread::JoinHandle::is_finished) {
                for join in cleanup.drain(..) {
                    if join.join().is_err() {
                        cleanup_failed = true;
                    }
                }
                if !cleanup_failed && shared.registry.reaper.idle() {
                    shared.close_connections();
                    // Every owner and MCP set is reaped, even if a view still
                    // retains its Session. No callback lock is held here.
                    shared.registry.clear();
                    return Err(Error::new("RuntimeInterrupted"));
                }
            }
            if startup.now() >= end {
                shared.close_connections();
                guard.remove_socket();
                // No timed join can force uninterruptible trusted host code
                // to return. Do not release authority while it still runs:
                // the real runtime exits with its lock held until process
                // death. No durable completion or queue-resume claim is made.
                #[cfg(not(test))]
                {
                    // SAFETY: immediate process termination is intentional
                    // after the bounded cooperative cleanup deadline.
                    unsafe { libc::_exit(130) }
                }
                #[cfg(test)]
                return Err(Error::new("RuntimeShutdownTimeout"));
            }
            thread::park_timeout(POLL);
            continue;
        }
        shared.registry.maintain();
        let active = shared.registry.active();
        if shared.transports.load(Ordering::Acquire) == 0
            && !active
            && (shared.attached.load(Ordering::Acquire) || startup.since(began) >= WAIT)
        {
            return Ok(());
        }
        thread::park_timeout(POLL);
    }
}
struct Saved {
    key: Vec<u8>,
    digest: [u8; 32],
    reply: Vec<u8>,
}
/// What this authority has already answered, keyed by the command's own key
/// rather than by a sequence: a client whose connection broke before its
/// reply arrived sends the same key again and reads the receipt it was owed,
/// and a key reused for a different command is refused instead of silently
/// answering the wrong question. The last `RECEIPTS` are kept; a key older
/// than that window is simply executed, which every action tolerates.
#[derive(Default)]
struct Receipts {
    saved: VecDeque<Saved>,
}
impl Receipts {
    fn previous(&self, key: &[u8], digest: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        let Some(saved) = self.saved.iter().find(|saved| saved.key == key) else {
            return Ok(None);
        };
        if &saved.digest == digest {
            Ok(Some(saved.reply.clone()))
        } else {
            Err(Error::new("RuntimeReceiptConflict"))
        }
    }
    fn keep(&mut self, key: &[u8], digest: [u8; 32], reply: &[u8]) {
        self.saved.push_back(Saved {
            key: key.into(),
            digest,
            reply: reply.into(),
        });
        while self.saved.len() > RECEIPTS {
            self.saved.pop_front();
        }
    }
}
fn handle(
    mut stream: UnixStream,
    identity: &Identity,
    incarnation: &str,
    shared: &Arc<Shared>,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    peer(&stream)?;
    let clock = Clock::default();
    write(&mut stream, &json::encode(&GreetingReply::Continue, 128)?)?;
    let greeting: Greeting = read(&mut stream, &clock)?;
    let reply = match matches(&greeting, identity) {
        Ok(()) => GreetingReply::Ready(Greeting {
            protocol: PROTOCOL,
            executable: identity.clone(),
            incarnation: incarnation.into(),
        }),
        Err(error) => {
            write(
                &mut stream,
                &json::encode(&GreetingReply::Refused(error.name().into()), 128)?,
            )?;
            return Err(error);
        }
    };
    write(&mut stream, &json::encode(&reply, 4096)?)?;
    let client = file::random()?;
    let mut view: Option<View> = None;
    loop {
        // An attached idle view may live indefinitely, including while its
        // editor is open. A partial frame still has one absolute deadline.
        let bytes = match read_command(&mut stream, &clock, view.is_some(), &shared.stopping)? {
            Some(bytes) => bytes,
            None => return Ok(()),
        };
        let command: Command = json::parse(&bytes)?;
        if command.incarnation != incarnation {
            write(
                &mut stream,
                &json::encode(&Reply::Failed("RuntimeIncarnation".into()), 4096)?,
            )?;
            return Ok(());
        }
        // A command names itself: a key this authority already answered reads
        // the same receipt instead of asking the session again, and a key
        // reused for different bytes is a caller bug, not a second answer.
        let key = command.key;
        if key.len() != KEY || key.iter().all(|byte| *byte == 0) {
            write(
                &mut stream,
                &json::encode(&Reply::Failed("RuntimeProtocol".into()), 4096)?,
            )?;
            return Ok(());
        }
        // The action, not the whole frame: a retry from another connection
        // carries another admission id and must still find its receipt.
        let digest = file::sha256(&json::encode(&command.action, FRAME)?);
        let cached = shared
            .receipts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .previous(&key, &digest);
        match cached {
            Ok(Some(reply)) => {
                write(&mut stream, &reply)?;
                continue;
            }
            Err(error) => {
                write(
                    &mut stream,
                    &json::encode(&Reply::Failed(error.name().into()), 4096)?,
                )?;
                return Ok(());
            }
            Ok(None) => {}
        }
        let mutation = !matches!(command.action, Action::Status { .. });
        // A snapshot is per view and an attach is per connection: neither can
        // be replayed to a later caller, so neither is a receipt.
        let answered = !matches!(command.action, Action::Status { .. } | Action::Open { .. });
        let result = if shared.stopping.load(Ordering::Acquire) && mutation {
            Err(Error::new("RuntimeStopping"))
        } else {
            match command.action {
                Action::Open {
                    path,
                    sessions,
                    seen: _,
                    name,
                } => {
                    if view.is_some()
                        || name
                            .as_ref()
                            .is_some_and(|name| !crate::text::valid_label(name))
                    {
                        Err(Error::new("RuntimeProtocol"))
                    } else {
                        let path = PathBuf::from(OsString::from_vec(path));
                        let sessions = PathBuf::from(OsString::from_vec(sessions));
                        shared
                            .attach(path, sessions, &client, name)
                            .map(|attached| {
                                let busy = attached.session.busy();
                                view = Some(attached);
                                Reply::Opened { busy }
                            })
                    }
                }
                action => match &view {
                    None => Err(Error::new("RuntimeProtocol")),
                    Some(view) => match action {
                        Action::StartScripted {
                            task,
                            seen,
                            name,
                            launch,
                        } => view
                            .session
                            .start_scripted(&client, command.id, task, seen, name, &launch)
                            .map(Reply::Admitted),
                        Action::Admit {
                            task,
                            seen,
                            queue,
                            expected,
                            returned,
                            launch,
                        } => view
                            .session
                            .acknowledge(&client, returned)
                            .and_then(|()| {
                                view.session.admit(
                                    &client, command.id, task, seen, queue, expected, &launch,
                                )
                            })
                            .map(Reply::Accepted),
                        Action::SubmitTarget {
                            text,
                            seen,
                            expected,
                            returned,
                            launch,
                        } => view
                            .session
                            .acknowledge(&client, returned)
                            .and_then(|()| {
                                view.session.submit_target(
                                    &client, command.id, text, seen, expected, &launch,
                                )
                            })
                            .map(Reply::Accepted),
                        Action::Status {
                            returned,
                            warnings,
                            claim,
                        } => shared
                            .registry
                            .status(&view.session, &client, returned, warnings, claim)
                            .map(Reply::Status),
                        Action::Acknowledge { through } => view
                            .session
                            .acknowledge(&client, through)
                            .map(|()| Reply::Changed(true)),
                        Action::Settle {
                            expected,
                            base,
                            now,
                            effort,
                        } => view
                            .session
                            .settle(expected, base.as_ref(), &now, effort)
                            .map(|()| Reply::Changed(true)),
                        Action::Answer { run, id, approval } => Ok(Reply::Changed(
                            shared.registry.answer(&view.session, run, id, approval),
                        )),
                        Action::Stop { run } => {
                            Ok(Reply::Changed(shared.registry.stop(&view.session, run)))
                        }
                        Action::SendNow { run } => {
                            Ok(Reply::Changed(shared.registry.send_now(&view.session, run)))
                        }
                        Action::Open { .. } => unreachable!("handled above"),
                    },
                },
            }
        };
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => Reply::Failed(error.name().into()),
        };
        let bytes = json::encode(&reply, FRAME)?;
        if answered {
            // Kept before the write: a reply the client never read is what a
            // retry with this key must still find.
            shared
                .receipts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .keep(&key, digest, &bytes);
        }
        write(&mut stream, &bytes)?;
    }
}
fn write(stream: &mut UnixStream, bytes: &[u8]) -> Result<()> {
    if bytes.len() > FRAME {
        return Err(Error::new("RuntimeFrameLimit"));
    }
    let clock = Clock::default();
    let end = clock.now() + WAIT;
    let length = (bytes.len() as u32).to_be_bytes();
    for mut part in [&length[..], bytes] {
        while !part.is_empty() {
            let left = end.saturating_duration_since(clock.now());
            if left.is_zero() {
                return Err(Error::new("Timeout"));
            }
            stream.set_write_timeout(Some(left))?;
            match stream.write(part) {
                Ok(0) => return Err(Error::new("RuntimeEof")),
                Ok(count) => part = &part[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}
fn read<T: DeserializeOwned>(stream: &mut UnixStream, clock: &Clock) -> Result<T> {
    let bytes = incoming(stream, clock)?.ok_or(Error::new("RuntimeEof"))?;
    json::parse(&bytes)
}
/// Only an authenticated, opened view gets an unbounded idle interval.
/// Peek without consuming: the bounded frame reader starts its one deadline
/// once the first length byte is available, never while an editor is open.
fn read_command(
    stream: &mut UnixStream,
    clock: &Clock,
    opened: bool,
    stopping: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    if opened {
        let mut first = [0u8; 1];
        loop {
            if stopping.load(Ordering::Acquire) {
                return Ok(None);
            }
            // SAFETY: valid socket and one writable byte; PEEK consumes no
            // input and DONTWAIT prevents a stalled view from blocking stop.
            let count = unsafe {
                libc::recv(
                    stream.as_raw_fd(),
                    first.as_mut_ptr().cast(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if count > 0 {
                break;
            }
            if count == 0 {
                return Ok(None);
            }
            let error = io::Error::last_os_error();
            if !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                return Err(error.into());
            }
            if clock.sleep(stopping, POLL).is_err() {
                return Ok(None);
            }
            thread::yield_now();
        }
    }
    incoming(stream, clock)
}
fn incoming(stream: &mut UnixStream, clock: &Clock) -> Result<Option<Vec<u8>>> {
    let end = clock.now() + WAIT;
    let mut head = [0; 4];
    match exact(stream, &mut head[..1], clock, end) {
        Err(error) if error.name() == "RuntimeEof" => return Ok(None),
        result => result?,
    }
    exact(stream, &mut head[1..], clock, end)?;
    let len = u32::from_be_bytes(head) as usize;
    if len == 0 || len > FRAME {
        return Err(Error::new("RuntimeFrameLimit"));
    }
    let mut bytes = vec![0; len];
    exact(stream, &mut bytes, clock, end)?;
    Ok(Some(bytes))
}
fn exact(
    stream: &mut UnixStream,
    mut bytes: &mut [u8],
    clock: &Clock,
    end: std::time::Instant,
) -> Result<()> {
    let running = crate::cancel::Flag::new(false);
    while !bytes.is_empty() {
        let left = end.saturating_duration_since(clock.now());
        if left.is_zero() {
            return Err(Error::new("Timeout"));
        }
        // SAFETY: bytes is the remaining writable output slice and the
        // descriptor is live. Per-call nonblocking I/O keeps test-clock and
        // real-clock waits on the same absolute frame deadline.
        let count = unsafe {
            libc::recv(
                stream.as_raw_fd(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if count == 0 {
            return Err(Error::new("RuntimeEof"));
        }
        if count > 0 {
            bytes = &mut bytes[count as usize..];
            continue;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => {
                clock.sleep(&running, left.min(POLL))?;
                thread::yield_now();
            }
            _ => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        policy::Approval,
        runtime::Client,
        session::Outcome,
        test_support::{self, HANG, Peer, call, chat, response, tempdir},
    };
    use serde_json::json;
    use std::os::unix::fs::symlink;

    fn identity() -> Identity {
        Identity::current().unwrap()
    }

    #[test]
    fn an_owned_bind_before_chmod_window_is_retried_without_connecting_or_launching() {
        let tmp = tempdir();
        let directory = Directory::open(tmp.path()).unwrap();
        let held = directory.file(&lock_name(), Open::Either).unwrap();
        assert!(file::lock(&held).unwrap());
        let path = socket_path(tmp.path()).unwrap();
        let _listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let error = check_socket(&path).unwrap_err();
        assert_eq!(error.name(), "RuntimeStarting");
        assert!(retry_startup(&error));
        assert!(
            !startup_available(tmp.path(), &identity(), None, 0).unwrap(),
            "the starting owner keeps arbitration"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        check_socket(&path).unwrap();
        assert!(path.exists());
        file::unlock(&held);
    }

    #[test]
    fn detached_child_fixture() {
        let Some(path) = std::env::var_os("LH_TEST_RUNTIME_SESSION") else {
            return;
        };
        // SAFETY: these POSIX process-identity queries take no pointers.
        let identities = unsafe { [libc::getpid(), libc::getsid(0), libc::getpgrp()] };
        fs::write(path, serde_json::to_vec(&identities).unwrap()).unwrap();
    }
    #[test]
    fn autostart_child_has_its_own_session_and_process_group() {
        use std::process::{Command, Stdio};
        let tmp = tempdir();
        let result = tmp.path().join("identities.json");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "runtime::transport::tests::detached_child_fixture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("config"))
            .env("XDG_STATE_HOME", tmp.path().join("state"))
            .env("XDG_CACHE_HOME", tmp.path().join("cache"))
            .env("LH_TEST_RUNTIME_SESSION", &result)
            .current_dir(tmp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        detached(&mut command);
        let mut child = command.spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        let clock = Clock::default();
        let end = clock.now() + HANG;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            if clock.now() >= end {
                let _ = child.kill();
                let _ = child.wait();
                panic!("detached fixture did not exit");
            }
            thread::yield_now();
        }
        let actual: [libc::pid_t; 3] = serde_json::from_slice(&fs::read(result).unwrap()).unwrap();
        assert_eq!(actual, [pid, pid, pid]);
        // SAFETY: these POSIX process-identity queries take no pointers.
        let parent = unsafe { [libc::getsid(0), libc::getpgrp()] };
        assert_ne!(
            actual[1], parent[0],
            "a process group alone does not detach the terminal session"
        );
        assert_ne!(actual[2], parent[1]);
    }
    #[test]
    fn signal_flag_stops_an_approval_waiter_and_cleans_socket_and_authority() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(Some(json!([call(
            0,
            "asked",
            "printf never-executed"
        )]))))]);
        let config_path = tmp.path().join("config.json");
        test_support::write(
            &config_path,
            test_support::config(json!({
                "endpoint": format!("{}/chat/completions", peer.url), "model": "synthetic", "cwd": tmp.path(), "command_descriptions": false,
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
        let interrupted = Arc::new(crate::cancel::Flag::new(false));
        let flag = interrupted.clone();
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let (done, completed) = mpsc::sync_channel(1);
        let join = thread::spawn(move || {
            let _ = done.send(serve_until(&root, Some(ready), Clock::test(None), &flag));
        });
        receive.recv_timeout(HANG).unwrap();
        let sessions = tmp.path().join("sessions");
        let path = sessions.join("one");
        let client =
            Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
        client.submit("initial", Some(0)).unwrap();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        loop {
            if !client.poll().unwrap().questions.is_empty() {
                break;
            }
            assert!(clock.now() < end, "approval was not published");
            thread::yield_now();
        }
        client.submit("queued\nnever executed", None).unwrap();
        // A private flag avoids changing the unit suite's process-wide signal
        // handlers. Production passes the flag installed by cancel::Signals.
        interrupted.store(true, Ordering::Release);
        let error = completed.recv_timeout(HANG).unwrap().unwrap_err();
        join.join().unwrap();
        assert_eq!(error.name(), "RuntimeInterrupted");
        assert!(!socket_path(tmp.path()).unwrap().exists());
        let held = Directory::open(tmp.path())
            .unwrap()
            .file(&lock_name(), Open::Either)
            .unwrap();
        assert!(
            file::lock(&held).unwrap(),
            "authority must be released only after cleanup"
        );
        file::unlock(&held);
        let records = test_support::records(&path.join("conversation.jsonl"));
        assert!(
            records
                .iter()
                .any(|record| record["type"] == "done" && record["error"] == "Cancelled")
        );
        assert!(!records.iter().any(|record| record["type"] == "message"
            && record["message"]["content"] == "queued\nnever executed"));
        assert_eq!(
            peer.finish().len(),
            1,
            "shutdown must not start another model request"
        );
    }
    #[test]
    fn a_key_answers_once_a_reused_key_with_another_command_is_refused_and_the_window_is_bounded() {
        let mut receipts = Receipts::default();
        let digest = [7; 32];
        assert_eq!(receipts.previous(b"first", &digest).unwrap(), None);
        receipts.keep(b"first", digest, b"accepted");
        assert_eq!(
            receipts.previous(b"first", &digest).unwrap(),
            Some(b"accepted".to_vec()),
            "a retry reads the receipt it was owed instead of executing"
        );
        assert_eq!(
            receipts.previous(b"first", &[8; 32]).unwrap_err().name(),
            "RuntimeReceiptConflict",
            "one key never answers two different commands"
        );
        assert_eq!(
            receipts.previous(b"second", &digest).unwrap(),
            None,
            "an unseen key executes"
        );
        for n in 0..RECEIPTS as u64 {
            receipts.keep(format!("key{n}").as_bytes(), digest, b"accepted");
        }
        assert_eq!(receipts.saved.len(), RECEIPTS);
        assert_eq!(
            receipts.previous(b"first", &digest).unwrap(),
            None,
            "a receipt older than the window executes again, which every action tolerates"
        );
    }
    #[test]
    fn startup_mismatches_explain_safe_recovery_without_retrying_actions() {
        for name in ["RuntimeProtocol", "RuntimeIdentity"] {
            let error = startup_error(Error::new(name));
            assert_eq!(error.name(), name);
            assert!(!retry_startup(&error));
            let report = error.report(false);
            assert!(report.contains("answers as another executable"));
            assert!(report.contains("do not delete sockets or locks"));
        }
        assert!(
            startup_error(Error::new("RuntimeClientLimit"))
                .facts()
                .is_empty()
        );
    }
    #[test]
    fn handshake_refuses_protocol_or_executable_mismatch_before_open() {
        let executable = Identity {
            path: b"/synthetic/executable".to_vec(),
            digest: [1; 32],
        };
        let mut greeting = Greeting {
            protocol: PROTOCOL,
            executable: executable.clone(),
            incarnation: String::new(),
        };
        assert!(matches(&greeting, &executable).is_ok());
        greeting.executable.path = b"/synthetic/symlink-to-executable".to_vec();
        assert!(matches(&greeting, &executable).is_ok());
        assert_ne!(
            greeting.executable.path, executable.path,
            "retain launch provenance"
        );
        greeting.protocol += 1;
        assert_eq!(
            matches(&greeting, &executable).unwrap_err().name(),
            "RuntimeProtocol"
        );
        greeting.protocol = PROTOCOL;
        greeting.executable.digest[0] ^= 1;
        assert_eq!(
            matches(&greeting, &executable).unwrap_err().name(),
            "RuntimeIdentity"
        );
    }
    #[test]
    fn opened_idle_frame_wait_survives_elapsed_wait_then_accepts_the_next_command() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let clock = Clock::test(None);
        let start = clock.now();
        let waiting = clock.clone();
        let (sent, received) = mpsc::sync_channel(1);
        let join = thread::spawn(move || {
            sent.send(read_command(
                &mut reader,
                &waiting,
                true,
                &AtomicBool::new(false),
            ))
            .unwrap();
        });
        let guard = Clock::default();
        let end = guard.now() + HANG;
        while clock.since(start) <= WAIT + POLL {
            assert!(
                matches!(received.try_recv(), Err(mpsc::TryRecvError::Empty)),
                "idle view ended before its next command"
            );
            assert!(guard.now() < end, "idle reader did not enter its wait");
            thread::yield_now();
        }
        assert!(matches!(
            received.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        let body = br#"{"incarnation":"synthetic","id":1,"action":{"action":"poll","cursor":null,"finished":0,"returned":0,"claim":false}}"#;
        let mut bytes = (body.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(body);
        writer.write_all(&bytes).unwrap();
        assert_eq!(
            received.recv_timeout(HANG).unwrap().unwrap().unwrap(),
            body.to_vec()
        );
        join.join().unwrap();
    }
    #[test]
    fn unopened_handshake_and_partial_opened_frames_share_one_bounded_deadline() {
        for (opened, bytes) in [
            (false, Vec::new()),
            (true, vec![0]),
            (true, vec![0, 0, 0, 2, b'x']),
        ] {
            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            writer.write_all(&bytes).unwrap();
            let clock = Clock::test(None);
            let start = clock.now();
            let error =
                read_command(&mut reader, &clock, opened, &AtomicBool::new(false)).unwrap_err();
            assert_eq!(error.name(), "Timeout");
            assert_eq!(clock.since(start), WAIT);
        }
    }
    #[test]
    fn opened_idle_wait_ends_on_peer_eof_or_authority_stop() {
        let (writer, mut reader) = UnixStream::pair().unwrap();
        drop(writer);
        assert!(
            read_command(
                &mut reader,
                &Clock::test(None),
                true,
                &AtomicBool::new(false)
            )
            .unwrap()
            .is_none()
        );
        let (_writer, mut reader) = UnixStream::pair().unwrap();
        assert!(
            read_command(
                &mut reader,
                &Clock::test(None),
                true,
                &AtomicBool::new(true)
            )
            .unwrap()
            .is_none()
        );
    }
    #[test]
    fn another_builds_running_runtime_shares_no_name_and_blocks_nothing() {
        let tmp = tempdir();
        let ours = identity();
        let older = Identity {
            path: b"/synthetic/older-build".to_vec(),
            digest: [0x5a; 32],
        };
        let theirs = socket(tmp.path(), &older).unwrap();
        assert_ne!(socket_path(tmp.path()).unwrap(), theirs);
        assert_ne!(ours.lock_name(), older.lock_name());
        // A live runtime of another build: its socket and its lock.
        let held = Directory::open(tmp.path())
            .unwrap()
            .file(&older.lock_name(), Open::Either)
            .unwrap();
        assert!(file::lock(&held).unwrap());
        let listener = UnixListener::bind(&theirs).unwrap();
        assert!(startup_available(tmp.path(), &ours, None, 0).unwrap());
        assert!(!startup_available(tmp.path(), &older, None, 0).unwrap());
        // The upgrade path: this build starts its own runtime beside it.
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let mut connection = connect(tmp.path(), &Clock::test(None)).unwrap();
        assert!(matches!(
            connection
                .call(Action::Open {
                    path: sessions.join("one").as_os_str().as_bytes().into(),
                    sessions: sessions.as_os_str().as_bytes().into(),
                    seen: Some(0),
                    name: None
                })
                .unwrap(),
            Reply::Opened { busy: None }
        ));
        drop(connection);
        join.join().unwrap().unwrap();
        assert!(!socket_path(tmp.path()).unwrap().exists());
        assert!(
            fs::symlink_metadata(&theirs).is_ok(),
            "this build's runtime touched another build's socket"
        );
        drop(listener);
        file::unlock(&held);
    }
    #[test]
    fn bounded_startup_requires_prior_child_exit_and_free_authority_lock() {
        let tmp = tempdir();
        let exited = AtomicBool::new(false);
        assert!(startup_available(tmp.path(), &identity(), None, 0).unwrap());
        assert!(!startup_available(tmp.path(), &identity(), Some(&exited), 1).unwrap());
        exited.store(true, Ordering::Release);
        let held = Directory::open(tmp.path())
            .unwrap()
            .file(&lock_name(), Open::Either)
            .unwrap();
        assert!(file::lock(&held).unwrap());
        assert!(!startup_available(tmp.path(), &identity(), Some(&exited), 1).unwrap());
        file::unlock(&held);
        assert!(startup_available(tmp.path(), &identity(), Some(&exited), 1).unwrap());
        assert!(!startup_available(tmp.path(), &identity(), Some(&exited), STARTS).unwrap());
    }
    #[test]
    fn startup_retries_only_discovery_failures_and_question_limit_keeps_its_static_name() {
        for name in ["FileNotFound", "RuntimeEof", "BrokenPipe"] {
            assert!(retry_startup(&Error::new(name)));
        }
        for code in [libc::ECONNREFUSED, libc::ECONNRESET] {
            assert!(retry_startup(&Error::from(io::Error::from_raw_os_error(
                code
            ))));
        }
        for name in [
            "RuntimeIdentity",
            "RuntimeProtocol",
            "RuntimeAmbiguous",
            "RuntimeClientLimit",
            "Timeout",
        ] {
            assert!(!retry_startup(&Error::new(name)));
        }
        for name in [
            "RuntimeQuestionLimit",
            "RuntimeClientLimit",
            "RuntimeIdentity",
            "RuntimeProtocol",
        ] {
            let error = remote_error(name.into());
            assert_eq!(error.name(), name);
            assert!(error.facts().is_empty());
        }
    }
    #[test]
    fn frames_reject_zero_and_oversize_before_allocating_payload_and_peer_uid_is_checked() {
        for length in [0, FRAME as u32 + 1] {
            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            peer(&reader).unwrap();
            writer.write_all(&length.to_be_bytes()).unwrap();
            let error = incoming(&mut reader, &Clock::test(None)).unwrap_err();
            assert_eq!(error.name(), "RuntimeFrameLimit");
        }
        assert!(
            json::parse::<Command>(
                br#"{"incarnation":"x","id":1,"id":1,"action":{"action":"stop","run":1}}"#
            )
            .is_err()
        );
    }
    #[test]
    fn socket_path_bound_and_canonical_aliases_are_explicit() {
        assert!(socket(Path::new(&format!("/{}", "a".repeat(104))), &identity()).is_err());
        let tmp = tempdir();
        let actual = tmp.path().join("actual");
        file::create_dir(&actual).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&actual, &alias).unwrap();
        assert_eq!(
            canonical(&alias.join("missing/session")).unwrap(),
            actual.join("missing/session")
        );
        let path = socket_path(tmp.path()).unwrap();
        fs::write(&path, b"not a socket").unwrap();
        assert_eq!(check_socket(&path).unwrap_err().name(), "UnsafePermissions");
        assert!(path.exists(), "unsafe artifacts must never be cleaned up");
    }
    #[test]
    fn blocked_cleanup_holds_idle_exit_and_shutdown_until_drained_or_deadline() {
        for timeout in [None, Some(false), Some(true)] {
            let tmp = tempdir();
            let sessions = tmp.path().join("sessions");
            file::create_dir(&sessions).unwrap();
            let model = Clock::test(None);
            let lifecycle = Clock::test(None);
            let reaper = super::super::reaper::Reaper::new(Clock::test(None)).unwrap();
            let registry =
                Registry::with_reaper(Some(sessions.clone()), model.clone(), true, reaper.clone());
            let (entered, release) = reaper.pause();
            reaper
                .try_retire(&Arc::new(crate::mcp::Servers::new(model.clone())))
                .unwrap();
            entered.recv_timeout(HANG).unwrap();
            let interrupted = Arc::new(crate::cancel::Flag::new(false));
            let root = tmp.path().to_owned();
            let serving = registry.clone();
            let stopping = interrupted.clone();
            let timer = lifecycle.clone();
            let (ready, receive) = mpsc::sync_channel(1);
            let join = thread::spawn(move || {
                serve_with_registry(&root, Some(ready), &stopping, timer, serving)
            });
            receive.recv_timeout(HANG).unwrap();
            let config_path = tmp.path().join("config.json");
            test_support::write(
                &config_path,
                test_support::config(json!({
                    "endpoint": "http://127.0.0.1:1/chat/completions", "model": "synthetic",
                    "cwd": tmp.path(), "command_descriptions": false,
                })),
            );
            let mut cfg = Config::load(&config_path, None).unwrap();
            cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
            let client = Client::open(
                &cfg,
                &sessions.join("idle"),
                &sessions,
                Some(0),
                None,
                Clock::test(None),
            )
            .unwrap();
            assert!(client.poll().unwrap().busy.is_none());
            drop(client);
            let guard_clock = Clock::default();
            let end = guard_clock.now() + HANG;
            while !registry.snapshot().is_empty() {
                assert!(
                    guard_clock.now() < end,
                    "idle owner was not retired off-loop"
                );
                thread::yield_now();
            }
            let observed = reaper.observations() + 2;
            while reaper.observations() < observed {
                assert!(
                    guard_clock.now() < end,
                    "authority stopped checking blocked cleanup"
                );
                thread::yield_now();
            }
            assert!(
                !join.is_finished(),
                "normal exit must include cleanup completion"
            );
            assert!(socket_path(tmp.path()).unwrap().exists());
            if let Some(deadline) = timeout {
                interrupted.store(true, Ordering::Release);
                while !registry.stopping() {
                    assert!(
                        guard_clock.now() < end,
                        "authority missed interruption while cleanup blocked"
                    );
                    thread::yield_now();
                }
                let observed = reaper.observations() + 2;
                while reaper.observations() < observed {
                    assert!(
                        guard_clock.now() < end,
                        "shutdown must keep checking cleanup completion"
                    );
                    thread::yield_now();
                }
                assert!(
                    !join.is_finished(),
                    "finished shutdown workers do not imply reaper idle"
                );
                if deadline {
                    lifecycle.advance(SHUTDOWN + Duration::from_millis(1));
                } else {
                    release.send(()).unwrap();
                }
            } else {
                release.send(()).unwrap();
            }
            while !join.is_finished() {
                assert!(
                    guard_clock.now() < end,
                    "authority did not finish cleanup/deadline handling"
                );
                thread::yield_now();
            }
            let result = join.join().unwrap();
            match timeout {
                None => result.unwrap(),
                Some(false) => assert_eq!(result.unwrap_err().name(), "RuntimeInterrupted"),
                Some(true) => {
                    assert_eq!(result.unwrap_err().name(), "RuntimeShutdownTimeout");
                    release.send(()).unwrap();
                }
            }
            reaper.drain();
            assert_eq!(
                model.wall_ms(),
                crate::clock::TEST_START_MS,
                "lifecycle time must not move model time"
            );
            assert!(!socket_path(tmp.path()).unwrap().exists());
        }
    }
    #[test]
    fn one_flock_winner_owns_stale_cleanup_and_closing_last_view_reaps_authority() {
        let tmp = tempdir();
        // A dead private socket is recoverable only by the flock winner.
        let stale = UnixListener::bind(socket_path(tmp.path()).unwrap()).unwrap();
        fs::set_permissions(
            socket_path(tmp.path()).unwrap(),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        drop(stale);
        let held = Directory::open(tmp.path())
            .unwrap()
            .file(&lock_name(), Open::Either)
            .unwrap();
        assert!(file::lock(&held).unwrap());
        serve(tmp.path(), None, Clock::test(None)).unwrap();
        assert!(
            socket_path(tmp.path()).unwrap().exists(),
            "loser must not remove the socket"
        );
        file::unlock(&held);
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let mut connection = connect(tmp.path(), &Clock::test(None)).unwrap();
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        assert!(matches!(
            connection
                .call(Action::Open {
                    path: sessions.join("one").as_os_str().as_bytes().into(),
                    sessions: sessions.as_os_str().as_bytes().into(),
                    seen: Some(0),
                    name: None
                })
                .unwrap(),
            Reply::Opened { busy: None }
        ));
        drop(connection);
        let clock = Clock::default();
        let end = clock.now() + HANG;
        while socket_path(tmp.path()).unwrap().exists() {
            assert!(
                clock.now() < end,
                "authority did not exit after last idle view"
            );
            thread::yield_now();
        }
        join.join().unwrap().unwrap();
    }
    #[test]
    fn open_protocol_preserves_raw_unix_bytes_even_without_filesystem_support() {
        let path = b"/root-\xff/sessions/session-\xfe".to_vec();
        let sessions = b"/root-\xff/sessions".to_vec();
        let action = Action::Open {
            path: path.clone(),
            sessions: sessions.clone(),
            seen: Some(0),
            name: None,
        };
        let bytes = json::encode(&action, 4096).unwrap();
        let Action::Open {
            path: actual_path,
            sessions: actual_sessions,
            ..
        } = json::parse(&bytes).unwrap()
        else {
            panic!("Open variant lost");
        };
        assert_eq!(actual_path, path);
        assert_eq!(actual_sessions, sessions);
    }

    #[test]
    fn client_open_attaches_non_utf8_root_and_session_paths_without_loss() {
        let tmp = tempdir();
        let root = tmp.path().join(OsString::from_vec(b"state-\xff".to_vec()));
        if let Err(error) = file::create_dir(&root) {
            if error.facts().iter().any(|fact| matches!(fact, Fact::Os(code) if *code == libc::ENOTSUP || *code == libc::EILSEQ)) {
                eprintln!("skipping non-UTF-8 filesystem attachment: this filesystem rejects raw non-UTF-8 names; wire roundtrip remains tested");
                return;
            }
            panic!("non-UTF-8 fixture creation failed: {error}");
        }
        let root = fs::canonicalize(root).unwrap();
        let sessions = root.join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join(OsString::from_vec(b"session-\xfe".to_vec()));
        assert!(sessions.to_str().is_none());
        assert!(path.to_str().is_none());
        // Keep config/cwd UTF-8: this regression is specifically the Open
        // transport, not JSON configuration or a session-record path field.
        let config_path = tmp.path().join("config.json");
        test_support::write(
            &config_path,
            test_support::config(json!({
                "endpoint": "http://127.0.0.1:1/chat/completions", "model": "synthetic",
                "cwd": tmp.path(), "command_descriptions": false,
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
        let serving_root = root.clone();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&serving_root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let first = Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
        let second =
            Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
        assert_eq!(first.session, path);
        assert_eq!(second.session, path);
        assert_eq!(first.incarnation, second.incarnation);
        assert!(first.poll().unwrap().busy.is_none());
        assert!(second.poll().unwrap().busy.is_none());
        assert!(
            !path.exists(),
            "idle attachment must not create the session"
        );

        // Raw bytes still reach the same canonical path validation. A bad
        // field is refused before attachment, not replaced or decoded lossily.
        let mut connection = connect(&root, &Clock::test(None)).unwrap();
        for bad in [Vec::new(), b"invalid\0path".to_vec()] {
            for bad_sessions in [false, true] {
                let error = connection
                    .call(Action::Open {
                        path: if bad_sessions {
                            path.as_os_str().as_bytes().into()
                        } else {
                            bad.clone()
                        },
                        sessions: if bad_sessions {
                            bad.clone()
                        } else {
                            sessions.as_os_str().as_bytes().into()
                        },
                        seen: Some(0),
                        name: None,
                    })
                    .err()
                    .unwrap();
                assert_eq!(error.name(), "RuntimeRejected");
                assert!(error.facts().contains(&Fact::Reason("InvalidPath".into())));
            }
        }
        drop(connection);
        drop(first);
        drop(second);
        let clock = Clock::default();
        let end = clock.now() + HANG;
        while socket_path(&root).unwrap().exists() {
            assert!(clock.now() < end, "non-UTF-8 root authority did not exit");
            thread::yield_now();
        }
        join.join().unwrap().unwrap();
    }
    #[test]
    fn send_now_interrupts_responses_and_approvals_and_restarts_fifo_over_transport() {
        for approval in [false, true] {
            let tmp = tempdir();
            let (arrived, arrival) = mpsc::sync_channel(2);
            let (release, released) = mpsc::sync_channel(1);
            let peer = Peer::serve(2, move |index, stream| {
                if index == 0 {
                    if approval {
                        stream
                            .write_all(&response(&chat(Some(json!([call(
                                0,
                                "cancelled-ask",
                                "printf never-executed"
                            )])))))
                            .unwrap();
                    } else {
                        // No final event, EOF, or natural completion: only
                        // cancellation permits the next request.
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100000\r\n\r\n").unwrap();
                    }
                    arrived.send(index).unwrap();
                    test_support::until_closed(stream, || {});
                } else {
                    arrived.send(index).unwrap();
                    released.recv_timeout(HANG).unwrap();
                    stream.write_all(&response(&chat(None))).unwrap();
                }
            });
            let config_path = tmp.path().join("config.json");
            test_support::write(
                &config_path,
                test_support::config(json!({
                    "endpoint":format!("{}/chat/completions",peer.url), "model":"synthetic",
                    "cwd":tmp.path(), "command_descriptions":false,
                })),
            );
            let mut cfg = Config::load(&config_path, None).unwrap();
            cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
            let sessions = tmp.path().join("sessions");
            file::create_dir(&sessions).unwrap();
            let path = sessions.join("one");
            let root = tmp.path().to_owned();
            let (ready, receive) = mpsc::sync_channel(1);
            let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
            receive.recv_timeout(HANG).unwrap();
            let mut client =
                Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
            assert!(!client.send_now(0).unwrap());
            let first = client.submit("initial", Some(0)).unwrap();
            assert_eq!(arrival.recv_timeout(HANG).unwrap(), 0);
            assert!(
                !client.send_now(first.run).unwrap(),
                "empty queue must not interrupt"
            );
            if approval {
                let clock = Clock::default();
                let end = clock.now() + HANG;
                loop {
                    if !client.poll().unwrap().questions.is_empty() {
                        break;
                    }
                    assert!(clock.now() < end, "approval was not published");
                    thread::yield_now();
                }
            }
            cfg.profile.model = "next-idle-only".into();
            client.configure(&cfg).unwrap();
            let one = client.submit("queued one\nfull text", None).unwrap();
            let two = client.submit("queued two", None).unwrap();
            assert!(one.queued && two.queued);
            assert!(!client.send_now(first.run + 1).unwrap());
            // Accepted follow-up work must not reload the mutable config or use
            // the queueing view's next launch instead of the original one.
            fs::write(config_path, b"invalid configuration").unwrap();
            assert!(client.send_now(first.run).unwrap());
            assert_eq!(arrival.recv_timeout(HANG).unwrap(), 1);
            let restarted = client.poll().unwrap();
            let next = restarted
                .busy
                .expect("follow-up is waiting for its response");
            assert_ne!(next, first.run);
            assert!(restarted.returned.is_empty());
            assert!(
                restarted.questions.is_empty(),
                "stop must resolve pending approvals"
            );
            assert!(
                restarted.pending.is_empty(),
                "all queued input enters the next request"
            );
            assert_eq!(restarted.finished.len(), 1);
            assert_eq!(restarted.finished[0].error.as_deref(), Some("Cancelled"));
            assert!(restarted.finished[0].recorded);
            assert!(
                !client.send_now(first.run).unwrap(),
                "stale force-send cannot retarget"
            );
            assert!(
                !client.stop(first.run).unwrap(),
                "stale stop cannot retarget"
            );
            release.send(()).unwrap();
            let clock = Clock::default();
            let end = clock.now() + HANG;
            loop {
                let update = client.poll().unwrap();
                if update.busy.is_none() {
                    // The preceding poll already advanced past the cancelled
                    // run; only the fresh completion is delivered here.
                    assert_eq!(update.finished.len(), 1);
                    assert_eq!(update.finished[0].run, next);
                    assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
                    assert!(update.finished[0].recorded);
                    assert!(update.returned.is_empty());
                    break;
                }
                assert!(clock.now() < end, "forced follow-up did not finish");
                thread::yield_now();
            }
            drop(client);
            while socket_path(tmp.path()).unwrap().exists() {
                assert!(clock.now() < end, "send-now authority did not exit");
                thread::yield_now();
            }
            join.join().unwrap().unwrap();
            let requests = peer.finish();
            assert_eq!(requests.len(), 2);
            let body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
            assert_eq!(body["model"], "synthetic");
            let users: Vec<_> = body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "user")
                .map(|message| message["content"].as_str().unwrap())
                .collect();
            assert_eq!(users, ["initial", "queued one\nfull text", "queued two"]);
        }
    }

    #[test]
    fn a_retried_answer_reads_the_receipt_it_was_owed_and_a_used_key_is_refused() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(
                0,
                "asked",
                "printf never-executed"
            )])))),
            response(&chat(None)),
        ]);
        let config_path = tmp.path().join("config.json");
        test_support::write(
            &config_path,
            test_support::config(
                json!({"endpoint":format!("{}/chat/completions",peer.url),"model":"synthetic","cwd":tmp.path(),"command_descriptions":false}),
            ),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let view = Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
        let other = Client::open(&cfg, &path, &sessions, None, None, Clock::test(None)).unwrap();
        let receipt = view.submit("initial", Some(0)).unwrap();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        let question = loop {
            let update = view.poll().unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                break question;
            }
            assert!(clock.now() < end, "question was not published");
            thread::yield_now();
        };
        // One command, one key, one answer. The action alone is compared, so a
        // retry from another connection still finds the receipt it was owed.
        let answer = || Action::Answer {
            run: receipt.run,
            id: question.id,
            approval: Approval::Deny,
        };
        let key = [5u8; KEY];
        {
            let mut connection = view.connection.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                matches!(
                    connection.call_keyed(key, answer()).unwrap(),
                    Reply::Changed(true)
                ),
                "the first answer settles the question"
            );
            assert!(
                matches!(
                    connection.call_keyed(key, answer()).unwrap(),
                    Reply::Changed(true)
                ),
                "the retry reads the reply it was owed and answers nothing twice"
            );
        }
        {
            let mut connection = other.connection.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                matches!(
                    connection.call_keyed(key, answer()).unwrap(),
                    Reply::Changed(true)
                ),
                "receipts belong to the authority, not to one connection"
            );
            assert!(
                matches!(
                    connection.call_keyed([6u8; KEY], answer()).unwrap(),
                    Reply::Changed(false)
                ),
                "a fresh key executes: the question is already answered"
            );
            match connection.call_keyed(key, Action::Stop { run: receipt.run }) {
                Ok(_) => panic!("one key never answers two different commands"),
                Err(error) => assert_eq!(error.name(), "RuntimeReceiptConflict"),
            }
        }
        drop(view);
        drop(other);
        let clock = Clock::default();
        let end = clock.now() + HANG;
        while socket_path(tmp.path()).unwrap().exists() {
            assert!(clock.now() < end, "replayed authority did not exit");
            thread::yield_now();
        }
        join.join().unwrap().unwrap();
    }

    #[test]
    fn two_independent_views_share_approval_queue_disconnect_and_first_answer() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([call(
                0,
                "asked",
                "printf never-executed"
            )])))),
            response(&chat(None)),
        ]);
        let config_path = tmp.path().join("config.json");
        test_support::write(
            &config_path,
            test_support::config(
                json!({"endpoint":format!("{}/chat/completions",peer.url),"model":"synthetic","cwd":tmp.path(),"command_descriptions":false}),
            ),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let first = Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
        let receipt = first.submit("initial", Some(0)).unwrap();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        let question = loop {
            let update = first.poll().unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                break question;
            }
            assert!(clock.now() < end, "question was not published");
            thread::yield_now();
        };
        let mut second =
            Client::open(&cfg, &path, &sessions, None, None, Clock::test(None)).unwrap();
        assert_eq!(first.incarnation, second.incarnation);
        assert_eq!(second.current_run(), Some(receipt.run));
        let old_launch = first.launch.clone();
        cfg.variables = Arc::new(crate::executor::Variables::new(vec![(
            "NEXT_IDLE_ONLY".into(),
            "changed".into(),
        )]));
        second.configure(&cfg).unwrap();
        assert_ne!(second.launch.variables, old_launch.variables);
        let queued = second.submit("queued\nfull multiline input", None).unwrap();
        assert!(queued.queued);
        assert_eq!(queued.run, receipt.run);
        assert_ne!(queued.client, receipt.client);
        drop(first);
        assert_eq!(
            second.poll().unwrap().questions.len(),
            1,
            "disconnect must retain runtime's reply sender"
        );
        assert!(
            !second
                .answer(receipt.run + 1, question.id, Approval::AllowOnce)
                .unwrap()
        );
        assert!(!second.stop(receipt.run + 1).unwrap());
        assert!(
            second
                .answer(receipt.run, question.id, Approval::Deny)
                .unwrap()
        );
        assert!(
            !second
                .answer(receipt.run, question.id, Approval::AllowOnce)
                .unwrap()
        );
        loop {
            let update = second.poll().unwrap();
            if let Some(finished) = update.finished.first() {
                assert_eq!(finished.outcome, Some(Outcome::Completed));
                assert!(finished.error.is_none());
                assert!(update.returned.is_empty());
                break;
            }
            assert!(clock.now() < end, "shared turn did not finish");
            thread::yield_now();
        }
        assert!(!second.busy());
        drop(second);
        while socket_path(tmp.path()).unwrap().exists() {
            assert!(clock.now() < end, "shared authority did not exit");
            thread::yield_now();
        }
        join.join().unwrap().unwrap();
        let requests = peer.finish();
        assert_eq!(requests.len(), 2, "views must not duplicate inference");
        let body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert!(
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["content"] == "queued\nfull multiline input")
        );
        let log = test_support::records(&path.join("conversation.jsonl"));
        assert!(
            log.iter()
                .any(|r| r["type"] == "policy" && r["approval"] == "deny")
        );
    }
    #[test]
    fn explicit_prompt_targets_preserve_observed_idle_run_and_incarnation_after_poll() {
        let tmp = tempdir();
        // Call IDs are unique across this conversation, not just one turn.
        let peer = Peer::start(
            (0..2)
                .flat_map(|index| {
                    [
                        response(&chat(Some(json!([call(
                            0,
                            &format!("asked-{index}"),
                            "printf never-executed"
                        )])))),
                        response(&chat(None)),
                    ]
                })
                .collect(),
        );
        let config_path = tmp.path().join("config.json");
        test_support::write(
            &config_path,
            test_support::config(json!({
                "endpoint": format!("{}/chat/completions", peer.url), "model": "synthetic",
                "cwd": tmp.path(), "command_descriptions": false,
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let first = Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
        let second =
            Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
        let observed_idle = second.current_run();
        assert_eq!(observed_idle, None);
        let incarnation = second.incarnation.clone();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        let (mut seen, mut old_run) = (Some(0), None);
        for index in 0..2 {
            let accepted = first
                .submit_target(&format!("initial-{index}"), seen, &incarnation, None)
                .unwrap();
            let asked = loop {
                let update = first.poll().unwrap();
                if let Some(asked) = update.questions.into_iter().next() {
                    assert_eq!(asked.run, accepted.run);
                    assert_eq!(asked.tool_call_id, format!("asked-{index}"));
                    break asked;
                }
                assert_eq!(
                    update.busy,
                    Some(accepted.run),
                    "target run ended before asking: {:?}",
                    update.finished
                );
                assert!(clock.now() < end, "target run did not ask");
                thread::yield_now();
            };
            second.poll().unwrap(); // refreshes the Client cache, not the caller's target
            assert_eq!(second.current_run(), Some(accepted.run));
            let before = second.connection.lock().unwrap().id;
            assert_eq!(
                second
                    .submit_target(
                        "wrong incarnation",
                        None,
                        "superseded-incarnation",
                        Some(accepted.run)
                    )
                    .unwrap_err()
                    .name(),
                "RuntimeIncarnation"
            );
            assert_eq!(
                second.connection.lock().unwrap().id,
                before,
                "incarnation refusal must not send a command"
            );
            assert_eq!(
                second
                    .submit_target("delayed idle", seen, &incarnation, observed_idle)
                    .unwrap_err()
                    .name(),
                "RuntimeChanged"
            );
            if let Some(old) = old_run {
                assert_ne!(old, accepted.run);
                assert_eq!(
                    second
                        .submit_target("delayed old run", None, &incarnation, Some(old))
                        .unwrap_err()
                        .name(),
                    "RuntimeChanged"
                );
            }
            let queued = second
                .submit_target(
                    &format!("queued-{index}"),
                    None,
                    &incarnation,
                    Some(accepted.run),
                )
                .unwrap();
            assert!(queued.queued);
            assert_eq!(queued.run, accepted.run);
            assert_eq!(second.poll().unwrap().pending, [queued]);
            assert!(first.answer(asked.run, asked.id, Approval::Deny).unwrap());
            let finished = loop {
                let update = second.poll().unwrap();
                if update.busy.is_none() {
                    break update;
                }
                assert!(clock.now() < end, "target run did not finish");
                thread::yield_now();
            };
            assert!(finished.pending.is_empty());
            assert_eq!(
                second
                    .submit_target("finished target", None, &incarnation, Some(accepted.run))
                    .unwrap_err()
                    .name(),
                "RuntimeChanged"
            );
            seen = finished.log_end;
            old_run = Some(accepted.run);
        }
        drop(first);
        drop(second);
        while socket_path(tmp.path()).unwrap().exists() {
            assert!(clock.now() < end, "target test authority did not exit");
            thread::yield_now();
        }
        join.join().unwrap().unwrap();
        assert_eq!(peer.finish().len(), 4);
        let users: Vec<_> = test_support::records(&path.join("conversation.jsonl"))
            .into_iter()
            .filter(|record| record["type"] == "message" && record["message"]["role"] == "user")
            .map(|record| record["message"]["content"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(users, ["initial-0", "queued-0", "initial-1", "queued-1"]);
    }
    #[test]
    fn scripted_client_fences_own_output_refuses_busy_names_and_shares_actual_cancellation() {
        let tmp = tempdir();
        let (arrived, arrival) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let peer = Peer::serve(3, move |n, stream| {
            if n != 0 {
                arrived.send(n).unwrap();
                released.recv_timeout(HANG).unwrap();
            }
            let body = if n == 1 {
                chat(Some(json!([call(
                    0,
                    "scripted-ask",
                    "printf never-executed"
                )])))
            } else {
                chat(None)
            };
            let _ = stream.write_all(&response(&body));
        });
        let config_path = tmp.path().join("config.json");
        test_support::write(
            &config_path,
            test_support::config(json!({
                "endpoint":format!("{}/chat/completions",peer.url), "model":"synthetic",
                "cwd":tmp.path(), "command_descriptions":false,
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let watcher =
            Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
        let script =
            Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
        let previous = watcher.submit("previous run", Some(0)).unwrap();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        let before = loop {
            let update = watcher.poll().unwrap();
            if update.busy.is_none() {
                assert_eq!(update.finished[0].run, previous.run);
                break update.log_end;
            }
            assert!(clock.now() < end, "previous run did not finish");
            thread::yield_now();
        };
        let admission = script
            .start_scripted(
                crate::turn::Task::Prompt("scripted root".into()),
                before,
                Some("admitted name"),
            )
            .unwrap();
        assert_eq!(admission.log_end, before);
        assert!(!admission.receipt.queued);
        assert_ne!(admission.receipt.run, previous.run);
        assert_eq!(arrival.recv_timeout(HANG).unwrap(), 1);
        assert_eq!(
            script
                .start_scripted(
                    crate::turn::Task::Prompt("must not queue".into()),
                    None,
                    Some("refused name"),
                )
                .unwrap_err()
                .name(),
            "SessionBusy"
        );
        assert!(!script.connection.lock().unwrap().claim);
        assert_eq!(
            watcher
                .submit("stale idle input", before)
                .unwrap_err()
                .name(),
            "RuntimeChanged"
        );
        let observed = watcher.poll().unwrap();
        assert_eq!(observed.busy, Some(admission.receipt.run));
        assert!(
            observed.pending.is_empty(),
            "refusals must not enqueue input"
        );
        let initial = script.poll().unwrap();
        assert!(!initial.resync);
        assert!(
            initial.finished.is_empty(),
            "old completions must be fenced out"
        );
        release.send(()).unwrap();
        let own = loop {
            let mut update = script.poll().unwrap();
            assert!(update.questions.is_empty());
            assert!(update.returned.is_empty());
            if !update.finished.is_empty() {
                assert_eq!(update.finished.len(), 1);
                break update.finished.remove(0);
            }
            assert!(clock.now() < end, "scripted root did not finish");
            thread::yield_now();
        };
        assert_eq!(own.run, admission.receipt.run);
        assert_eq!(own.outcome, Some(Outcome::ApprovalRequired));
        assert!(own.recorded);
        assert!(own.done.is_none(), "durable Done comes only from the log");
        let mut tail = crate::session::Tail::scripted(&path, admission.log_end.unwrap_or(0));
        let durable = tail.read_through(own.log_end.unwrap()).unwrap().unwrap();
        assert_eq!(tail.bytes(), own.log_end.unwrap());
        assert!(durable.records.iter().any(|(_, record)| {
            matches!(record, crate::session::Record::Message { message } if message.content.as_deref() == Some("scripted root"))
        }));
        assert!(!durable.records.iter().any(|(_, record)| {
            matches!(record, crate::session::Record::Message { message } if message.content.as_deref() == Some("previous run"))
        }));
        let history = crate::session::history(&path, &crate::cancel::Flag::new(false)).unwrap();
        assert_eq!(
            history.settings.unwrap().name.as_deref(),
            Some("admitted name")
        );
        let cancelled = script
            .start_scripted(
                crate::turn::Task::Prompt("cancelled scripted root".into()),
                own.log_end,
                None,
            )
            .unwrap();
        assert_eq!(arrival.recv_timeout(HANG).unwrap(), 2);
        assert_eq!(watcher.poll().unwrap().busy, Some(cancelled.receipt.run));
        assert!(watcher.stop(cancelled.receipt.run).unwrap());
        release.send(()).unwrap();
        loop {
            let update = script.poll().unwrap();
            if let Some(finished) = update.finished.first() {
                assert_eq!(finished.run, cancelled.receipt.run);
                assert_eq!(finished.error.as_deref(), Some("Cancelled"));
                break;
            }
            assert!(clock.now() < end, "shared cancellation did not finish");
            thread::yield_now();
        }
        drop(script);
        drop(watcher);
        while socket_path(tmp.path()).unwrap().exists() {
            assert!(clock.now() < end, "scripted test authority did not exit");
            thread::yield_now();
        }
        join.join().unwrap().unwrap();
        assert_eq!(peer.finish().len(), 3);
    }
    #[test]
    fn received_recovery_survives_poll_and_detach_until_explicit_delivery_ack() {
        for targeted in [false, true] {
            let tmp = tempdir();
            let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
            let config_path = tmp.path().join("config.json");
            test_support::write(
                &config_path,
                test_support::config(json!({
                    "endpoint": format!("{}/chat/completions", peer.url), "model": "synthetic",
                    "cwd": tmp.path(), "command_descriptions": false,
                })),
            );
            let mut cfg = Config::load(&config_path, None).unwrap();
            cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
            let sessions = tmp.path().join("sessions");
            file::create_dir(&sessions).unwrap();
            let path = sessions.join("one");
            let root = tmp.path().to_owned();
            let (ready, receive) = mpsc::sync_channel(1);
            let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
            receive.recv_timeout(HANG).unwrap();
            let first =
                Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
            // A held writer refuses before header, prompt, or Done writes.
            let (writer, _) = crate::session::Session::open(&path).unwrap();
            let text = "receive only\nwhole recovered text\n";
            let receipt = first.submit(text, Some(0)).unwrap();
            let clock = Clock::default();
            let end = clock.now() + HANG;
            let offered = loop {
                let update = first.poll().unwrap();
                if update.busy.is_none() {
                    break update;
                }
                assert!(clock.now() < end, "refused turn did not finish");
                thread::yield_now();
            };
            assert_eq!(offered.finished.len(), 1);
            assert!(!offered.finished[0].recorded);
            assert_eq!(offered.finished[0].error.as_deref(), Some("SessionBusy"));
            assert_eq!(offered.returned.len(), 1);
            assert_eq!(offered.returned[0].receipt, receipt);
            assert_eq!(offered.returned[0].text, text);
            assert!(
                fs::read(path.join("conversation.jsonl"))
                    .unwrap()
                    .is_empty()
            );
            assert!(
                first.poll().unwrap().returned.is_empty(),
                "offers are locally deduplicated"
            );
            assert_eq!(
                first.connection.lock().unwrap().returned,
                0,
                "receive is not application"
            );
            assert_eq!(
                first
                    .acknowledge(offered.returned[0].sequence + 1)
                    .unwrap_err()
                    .name(),
                "RuntimeCursor"
            );
            drop(writer);
            let second =
                Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap();
            // The unacknowledged holder must not block independent work that
            // fits alongside its still-reserved full recovery text.
            second
                .start_scripted(
                    crate::turn::Task::Prompt("independent".into()),
                    Some(0),
                    None,
                )
                .unwrap();
            assert!(!second.connection.lock().unwrap().claim);
            loop {
                let update = second.poll().unwrap();
                assert!(
                    update.returned.is_empty(),
                    "attached origin retains recovery rights"
                );
                if update.busy.is_none() {
                    assert!(update.finished.last().unwrap().recorded);
                    assert_eq!(
                        update.finished.last().unwrap().outcome,
                        Some(Outcome::Completed)
                    );
                    break;
                }
                assert!(clock.now() < end, "independent work did not finish");
                thread::yield_now();
            }
            drop(first); // no delivery acknowledgment, despite two receives
            assert!(second.status(false).unwrap().returned.is_empty());
            let receiver =
                Client::open(&cfg, &path, &sessions, None, None, Clock::test(None)).unwrap();
            let recovered = loop {
                assert!(
                    second.poll().unwrap().returned.is_empty(),
                    "scripted polling must leave orphaned input to ordinary views"
                );
                let update = receiver.poll().unwrap();
                if !update.returned.is_empty() {
                    break update;
                }
                assert!(clock.now() < end, "orphaned recovery was lost on detach");
                thread::yield_now();
            };
            assert_eq!(recovered.returned.len(), 1);
            assert_eq!(recovered.returned[0].receipt, receipt);
            assert_eq!(recovered.returned[0].text, text);
            let through = recovered.returned[0].sequence;
            // Represent actual UI apply/browser write, not a background poll.
            receiver.acknowledge(through).unwrap();
            receiver.acknowledge(through).unwrap(); // frees once
            assert_eq!(receiver.connection.lock().unwrap().returned, through);
            let accepted = if targeted {
                receiver.submit_target(
                    "after actual delivery",
                    recovered.log_end,
                    &receiver.incarnation,
                    None,
                )
            } else {
                receiver.submit("after actual delivery", recovered.log_end)
            }
            .unwrap(); // no intervening acknowledgment poll
            assert!(!accepted.queued);
            loop {
                let update = receiver.poll().unwrap();
                assert!(update.returned.is_empty());
                if update.busy.is_none() {
                    assert!(update.finished.last().unwrap().recorded);
                    assert_eq!(
                        update.finished.last().unwrap().outcome,
                        Some(Outcome::Completed)
                    );
                    break;
                }
                assert!(clock.now() < end, "post-delivery submit did not finish");
                thread::yield_now();
            }
            drop(receiver);
            drop(second);
            while socket_path(tmp.path()).unwrap().exists() {
                assert!(clock.now() < end, "delivery test authority did not exit");
                thread::yield_now();
            }
            join.join().unwrap().unwrap();
            assert_eq!(
                peer.finish().len(),
                2,
                "receiving recovery must not replay effects"
            );
            let users: Vec<_> = test_support::records(&path.join("conversation.jsonl"))
                .into_iter()
                .filter(|record| record["type"] == "message" && record["message"]["role"] == "user")
                .map(|record| record["message"]["content"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(users, ["independent", "after actual delivery"]);
        }
    }
    #[test]
    fn full_transport_cap_returns_explicit_refusal_without_disclosing_identity_or_evicting_views() {
        let tmp = tempdir();
        let config_path = tmp.path().join("config.json");
        test_support::write(
            &config_path,
            test_support::config(json!({
                "endpoint": "http://127.0.0.1:1/chat/completions", "model": "synthetic",
                "cwd": tmp.path(), "command_descriptions": false,
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(crate::executor::Variables::new(Vec::new()));
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let sessions = tmp.path().join("sessions");
        let path = sessions.join("one");
        let clients: Vec<_> = (0..CLIENTS)
            .map(|_| {
                Client::open(&cfg, &path, &sessions, Some(0), None, Clock::test(None)).unwrap()
            })
            .collect();
        // No greeting or executable identity has been sent by this peer.
        let mut stream = connect_socket(&socket(tmp.path(), &identity()).unwrap()).unwrap();
        let refusal: serde_json::Value = read(&mut stream, &Clock::default()).unwrap();
        assert_eq!(
            refusal,
            json!({"status":"refused", "value":"RuntimeClientLimit"})
        );
        assert!(incoming(&mut stream, &Clock::default()).unwrap().is_none());
        // The real client must preserve the static refusal, not retry discovery
        // until it turns into RuntimeStartup or attempt an autostart.
        let error = Client::open(
            &cfg,
            &sessions.join("excess"),
            &sessions,
            Some(0),
            None,
            Clock::test(None),
        )
        .err()
        .unwrap();
        assert_eq!(error.name(), "RuntimeClientLimit");
        assert!(error.facts().is_empty());
        assert!(!retry_startup(&error));
        assert!(clients.first().unwrap().poll().unwrap().busy.is_none());
        assert!(clients.last().unwrap().poll().unwrap().busy.is_none());
        assert!(!sessions.join("excess").exists());
        drop(stream);
        drop(clients);
        let clock = Clock::default();
        let end = clock.now() + HANG;
        while !join.is_finished() {
            assert!(clock.now() < end, "capacity test authority did not exit");
            thread::yield_now();
        }
        join.join().unwrap().unwrap();
        assert!(!socket_path(tmp.path()).unwrap().exists());
    }
    #[test]
    fn attached_session_and_transport_caps_refuse_whole_without_evicting_views() {
        let tmp = tempdir();
        let shared = Arc::new(Shared {
            root: tmp.path().to_owned(),
            registry: Registry::new(Some(tmp.path().join("sessions")), Clock::test(None), true)
                .unwrap(),
            transports: AtomicUsize::new(0),
            next_transport: AtomicU64::new(0),
            connections: Mutex::new(BTreeMap::new()),
            receipts: Mutex::new(Receipts::default()),
            stopping: AtomicBool::new(false),
            attached: AtomicBool::new(false),
        });
        let transports: Vec<_> = (0..CLIENTS).map(|_| shared.reserve().unwrap()).collect();
        assert!(shared.reserve().is_none());
        assert_eq!(shared.transports.load(Ordering::Acquire), CLIENTS);
        drop(transports);
        assert_eq!(shared.transports.load(Ordering::Acquire), 0);
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let views: Vec<_> = (0..SESSIONS)
            .map(|n| {
                shared
                    .attach(
                        sessions.join(format!("s-{n}")),
                        sessions.clone(),
                        &format!("view-{n}"),
                        None,
                    )
                    .unwrap()
            })
            .collect();
        assert_eq!(
            shared
                .attach(sessions.join("excess"), sessions.clone(), "excess", None)
                .err()
                .unwrap()
                .name(),
            "RuntimeSessionLimit"
        );
        assert_eq!(shared.registry.snapshot().len(), SESSIONS);
        let another = shared
            .attach(sessions.join("s-0"), sessions, "another", None)
            .unwrap();
        assert!(Arc::ptr_eq(&another.session, &views[0].session));
    }
}
