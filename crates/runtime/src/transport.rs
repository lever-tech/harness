//! Length-prefixed JSON over a private Unix socket: one thread per
//! connection, blocking reads with deadlines. A view's command connection is
//! answered command by command; its watch connection waits on the session's
//! version. Slow views never participate in engine callbacks.
use super::{owner::Session, reaper::Reaper, registry::Registry};
use lh_core::error::{Error, Result};
use lh_core::json;
use lh_core::lock;
use lh_host::{
    client::{
        Action, AdmitReply, Command, FRAME, Greeting, GreetingReply, Identity, Reply, WAIT, WATCH,
        canonical, incoming, matches, read, socket, write,
    },
    clock::{Clock, Wake},
    file::{self, Directory},
    socket::PrivateSocket,
};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::{self, Write},
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStringExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const CLIENTS: usize = 64;
#[cfg(test)]
const SESSIONS: usize = 32;
const SHUTDOWN: Duration = Duration::from_secs(5);
/// How long an idle authority outlives its last connection, so a view that
/// lets go between requests and attaches again at once (serve's idle tick)
/// finds the same authority rather than racing its exit.
const LINGER: Duration = Duration::from_millis(250);
/// Resource exhaustion leaves the listener readable. Back off only that
/// source, not maintenance, socket lifecycle events or shutdown signals.
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

fn accept_retry(error: &io::Error, now: Instant) -> Option<Instant> {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::ENOBUFS)
    )
    .then_some(now + ACCEPT_RETRY)
}

/// Whether the listener may participate, and the earliest concrete deadline.
/// An expired retry never installs a periodic timer on the ordinary idle path.
fn accept_wait(
    retry: Option<Instant>,
    now: Instant,
    due: Option<Duration>,
) -> (bool, Option<Duration>) {
    match retry.filter(|until| *until > now) {
        Some(until) => {
            let left = until.duration_since(now);
            (false, Some(due.map_or(left, |due| due.min(left))))
        }
        None => (true, due),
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
struct Shared {
    root: PathBuf,
    registry: Arc<Registry>,
    transports: AtomicUsize,
    next_transport: AtomicU64,
    connections: Mutex<BTreeMap<u64, UnixStream>>,
    /// Open views by the name a watch connection joins them with.
    views: Mutex<BTreeMap<String, Weak<Session>>>,
    stopping: AtomicBool,
    attached: AtomicBool,
}
struct Transport {
    shared: Arc<Shared>,
    id: u64,
}
impl Transport {
    fn track(&self, stream: &UnixStream) -> Result<()> {
        lock(&self.shared.connections).insert(self.id, stream.try_clone()?);
        Ok(())
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        lock(&self.shared.connections).remove(&self.id);
        self.shared.transports.fetch_sub(1, Ordering::AcqRel);
        // The last connection gone may let the authority exit.
        self.shared.registry.wake.poke();
    }
}
struct View {
    session: Arc<Session>,
    client: String,
    shared: Arc<Shared>,
}
impl Drop for View {
    fn drop(&mut self) {
        lock(&self.shared.views).remove(&self.client);
        self.session.detach(&self.client);
        // Its watch, if one waits, ends rather than outliving the view.
        self.session.signal.nudge();
    }
}
impl Shared {
    fn reserve(self: &Arc<Self>) -> Option<Transport> {
        self.transports
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < CLIENTS).then_some(count + 1)
            })
            .ok()?;
        let id = match self
            .next_transport
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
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
        for stream in lock(&self.connections).values() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }
    fn attach(
        self: &Arc<Self>,
        path: PathBuf,
        sessions: PathBuf,
        client: &str,
        name: Option<String>,
        existing: bool,
    ) -> Result<View> {
        if self.stopping.load(Ordering::Acquire) {
            return Err(Error::new("RuntimeStopping"));
        }
        let path = canonical(&path)?;
        let sessions = canonical(&sessions)?;
        if sessions.parent() != Some(self.root.as_path()) {
            return Err(Error::new("RuntimeRoot"));
        }
        let session = match existing {
            true => self.registry.resident(&path)?,
            false => self.registry.session(&path)?,
        };
        session.attach(client, name)?;
        self.attached.store(true, Ordering::Release);
        lock(&self.views).insert(client.into(), Arc::downgrade(&session));
        Ok(View {
            session,
            client: client.into(),
            shared: self.clone(),
        })
    }
}
#[cfg(any(test, feature = "testing"))]
pub(super) fn serve(root: &Path, ready: Option<mpsc::SyncSender<()>>, clock: Clock) -> Result<()> {
    serve_until(
        root,
        ready,
        clock,
        &lh_host::cancel::Flag::new(false),
        Wake::new()?,
    )
}
/// The real socket/registry/owner loop, on another thread in the same process
/// so a root-scoped physical observer includes workers as well as the view.
#[cfg(any(test, feature = "testing"))]
pub(super) fn testing(root: &Path, action: impl FnOnce()) {
    testing_registry(root, |_| action())
}
#[cfg(any(test, feature = "testing"))]
pub(super) fn testing_registry(root: &Path, action: impl FnOnce(&Arc<Registry>)) {
    struct Stop {
        flag: Arc<lh_host::cancel::Flag>,
        wake: Arc<Wake>,
    }
    impl Drop for Stop {
        fn drop(&mut self) {
            self.flag.store(true, std::sync::atomic::Ordering::Release);
            self.wake.poke();
        }
    }
    let registry = Registry::new(Some(root.join("sessions")), Clock::test(None), true).unwrap();
    let flag = Arc::new(lh_host::cancel::Flag::new(false));
    let wake = registry.wake.clone();
    std::thread::scope(|scope| {
        let (ready, receive) = mpsc::sync_channel(1);
        let (done, completed) = mpsc::sync_channel(1);
        let serving_flag = flag.clone();
        let serving = registry.clone();
        scope.spawn(move || {
            let _ = done.send(serve_with_registry(
                root,
                Some(ready),
                &serving_flag,
                Clock::default(),
                serving,
            ));
        });
        // Drop before scoped join even if the acceptance assertion unwinds.
        let stop = Stop { flag, wake };
        receive
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        action(&registry);
        drop(stop);
        let answer = completed
            .recv_timeout(std::time::Duration::from_secs(3))
            .unwrap();
        assert!(answer.is_ok() || answer.unwrap_err().name() == "RuntimeInterrupted");
    });
}
/// The `__runtime` process: a caught signal wakes the loop at once.
pub(super) fn serve_signalled(
    root: &Path,
    clock: Clock,
    interrupted: &lh_host::cancel::Flag,
) -> Result<()> {
    let wake = Wake::new()?;
    lh_host::cancel::wake_on_signal(wake.fd());
    serve_until(root, None, clock, interrupted, wake)
}
/// Serve until idle or `interrupted`; whoever sets `interrupted` pokes
/// `wake`.
fn serve_until(
    root: &Path,
    ready: Option<mpsc::SyncSender<()>>,
    clock: Clock,
    interrupted: &lh_host::cancel::Flag,
    wake: Arc<Wake>,
) -> Result<()> {
    let root = canonical(root)?;
    // Lifecycle cleanup must not consume the model/test clock.
    let reaper = Reaper::new(Clock::default(), Some(wake.clone()))?;
    let registry = Registry::with_reaper(Some(root.join("sessions")), clock, true, reaper, wake)?;
    serve_with_registry(&root, ready, interrupted, Clock::default(), registry)
}
fn serve_with_registry(
    root: &Path,
    ready: Option<mpsc::SyncSender<()>>,
    interrupted: &lh_host::cancel::Flag,
    lifecycle: Clock,
    registry: Arc<Registry>,
) -> Result<()> {
    let root = canonical(root)?;
    let identity = Identity::current()?;
    // The name is checked against the platform's bound before binding.
    socket(&root, &identity)?;
    let directory = Directory::open(&root)?;
    // Another authority of this build holds the lock: it serves this root.
    let guard = match PrivateSocket::bind(directory, &identity.socket_name(), &identity.lock_name())
    {
        Err(error) if error.name() == "SocketInUse" => return Ok(()),
        bound => bound?,
    };
    let paths = guard.watch()?;
    let listener = &guard.listener;
    listener.set_nonblocking(true)?;
    let incarnation = registry.incarnation().to_owned();
    let wake = registry.wake.clone();
    let shared = Arc::new(Shared {
        root: root.clone(),
        registry,
        transports: AtomicUsize::new(0),
        next_transport: AtomicU64::new(0),
        connections: Mutex::new(BTreeMap::new()),
        views: Mutex::new(BTreeMap::new()),
        stopping: AtomicBool::new(false),
        attached: AtomicBool::new(false),
    });
    if let Some(ready) = ready {
        let _ = ready.send(());
    }
    let startup = lifecycle;
    let began = startup.now();
    let mut stopping = None;
    let mut idle_since = None;
    let mut cleanup = Vec::new();
    let mut cleanup_failed = false;
    let mut accept_after = None;
    loop {
        if (interrupted.load(Ordering::Acquire) || !paths.valid()) && stopping.is_none() {
            shared.stopping.store(true, Ordering::Release);
            stopping = Some(startup.now() + SHUTDOWN);
            let (workers, failed) = begin_shutdown(&shared, &wake);
            cleanup = workers;
            cleanup_failed = failed;
        }
        // Bound accepts per pass so flooding transports cannot starve reaping.
        let (accepting, _) = accept_wait(accept_after, startup.now(), None);
        for _ in 0..if stopping.is_some() || !accepting {
            0
        } else {
            CLIENTS
        } {
            let (stream, _) = match listener.accept() {
                Ok(accepted) => accepted,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                // Keep authority over accepted work, but do not poll a
                // readable listener again until resource retry is due.
                Err(error) => {
                    accept_after = accept_retry(&error, startup.now());
                    break;
                }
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
                    return Err(Error::new(Error::RUNTIME_INTERRUPTED));
                }
            }
            if startup.now() >= end {
                shared.close_connections();
                guard.remove();
                // No timed join can force uninterruptible trusted host code
                // to return. Do not release authority while it still runs:
                // the real runtime exits with its lock held until process
                // death. No durable completion or queue-resume claim is made.
                #[cfg(not(any(test, feature = "testing")))]
                {
                    // SAFETY: immediate process termination is intentional
                    // after the bounded cooperative cleanup deadline.
                    unsafe { libc::_exit(130) }
                }
                #[cfg(any(test, feature = "testing"))]
                return Err(Error::new("RuntimeShutdownTimeout"));
            }
            // A cleanup worker or the reaper pokes when it is done.
            wake.wait(None, Some(end.saturating_duration_since(startup.now())));
            continue;
        }
        shared.registry.maintain();
        let active = shared.registry.active();
        let attached = shared.attached.load(Ordering::Acquire);
        let idle = shared.transports.load(Ordering::Acquire) == 0 && !active;
        let since = *idle_since.get_or_insert_with(|| startup.now());
        if !idle {
            idle_since = None;
        }
        let left = match attached {
            true => LINGER.saturating_sub(startup.since(since)),
            false => WAIT.saturating_sub(startup.since(began)),
        };
        if idle && left.is_zero() {
            return Ok(());
        }
        // Sleep until a connection, a change, or the next due moment: an
        // owner's timer, or the end of an idle authority's wait.
        let mut due = shared.registry.due();
        if idle || !attached {
            due = Some(due.map_or(left, |due| due.min(left)));
        }
        let (accepting, due) = accept_wait(accept_after, startup.now(), due);
        let sources = [paths.fd(), listener.as_raw_fd()];
        wake.wait_on(&sources[..if accepting { 2 } else { 1 }], due);
    }
}
fn begin_shutdown(shared: &Shared, wake: &Arc<Wake>) -> (Vec<thread::JoinHandle<()>>, bool) {
    let mut cleanup = Vec::new();
    let mut cleanup_failed = false;
    shared.registry.interrupt();
    let sessions = shared.registry.snapshot();
    // Waiting for work to stop or reaping MCP can wait on trusted
    // host/kernel code. Keep it off the bounded authority loop.
    // At most SESSIONS cleanup workers exist, and authority stays held.
    for session in sessions {
        let done = wake.clone();
        match thread::Builder::new()
            .name("runtime-stop".into())
            .spawn(move || {
                session.shutdown();
                done.poke();
            }) {
            Ok(join) => cleanup.push(join),
            Err(_) => cleanup_failed = true,
        }
    }
    (cleanup, cleanup_failed)
}
fn handle(
    mut stream: UnixStream,
    identity: &Identity,
    incarnation: &str,
    shared: &Arc<Shared>,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    lh_host::socket::peer(&stream)?;
    write(&mut stream, &json::encode(&GreetingReply::Continue, 128)?)?;
    let greeting: Greeting = read(&mut stream, WAIT)?;
    let reply = match matches(&greeting, identity) {
        Ok(()) => GreetingReply::Ready(Greeting {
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
    let mut connection = Connection {
        shared,
        opener: file::random()?,
        view: None,
        joined: None,
        editor: Default::default(),
        watch_wake: None,
    };
    loop {
        // An opened view may stay idle indefinitely, including while its
        // editor is open; a stop closes the socket under it. A partial frame
        // still has one absolute deadline.
        let idle = connection.view.is_some() || connection.joined.is_some();
        let bytes = match incoming(&mut stream, (!idle).then_some(WAIT))? {
            Some(bytes) => bytes,
            None => return Ok(()),
        };
        let command: Command = json::parse(&bytes)?;
        if command.incarnation != incarnation {
            write(
                &mut stream,
                &json::encode(&Reply::Failed(Error::new("RuntimeIncarnation")), 4096)?,
            )?;
            return Ok(());
        }
        let reply = connection
            .dispatch(command, &stream)
            .unwrap_or_else(Reply::Failed);
        write(&mut stream, &json::encode(&reply, FRAME)?)?;
    }
}
/// One command connection owns its attachment and finite upload scratch.
struct Connection<'a> {
    shared: &'a Arc<Shared>,
    opener: String,
    view: Option<View>,
    joined: Option<(Arc<Session>, String)>,
    editor: lh_core::projection::Assembly,
    watch_wake: Option<Arc<Wake>>,
}
impl Connection<'_> {
    fn dispatch(&mut self, command: Command, stream: &UnixStream) -> Result<Reply> {
        let existing = matches!(&command.action, Action::Attach { .. });
        let action = match command.action {
            Action::Attach { path, sessions } => Action::Open {
                path,
                sessions,
                name: None,
            },
            action => action,
        };
        let mutation = !matches!(
            action,
            Action::Status { .. } | Action::Watch { .. } | Action::Wake | Action::Activity { .. }
        );
        let target = match (&self.view, &self.joined) {
            (Some(view), _) => Some((view.session.clone(), view.client.clone())),
            (None, Some((session, client))) => Some((session.clone(), client.clone())),
            (None, None) => None,
        };
        if self.shared.stopping.load(Ordering::Acquire) && mutation {
            Err(Error::new("RuntimeStopping"))
        } else {
            match (action, target) {
                (Action::Open { .. } | Action::Join { .. }, Some(_)) => {
                    Err(Error::new(Error::RUNTIME_PROTOCOL))
                }
                (
                    Action::Open {
                        path,
                        sessions,
                        name,
                    },
                    None,
                ) => {
                    if name
                        .as_ref()
                        .is_some_and(|name| !lh_core::text::valid_label(name))
                    {
                        Err(Error::new(Error::RUNTIME_PROTOCOL))
                    } else {
                        let path = PathBuf::from(OsString::from_vec(path));
                        let sessions = PathBuf::from(OsString::from_vec(sessions));
                        self.shared
                            .attach(path, sessions, &self.opener, name, existing)
                            .map(|attached| {
                                let busy = attached.session.busy();
                                self.view = Some(attached);
                                Reply::Opened {
                                    busy,
                                    view: self.opener.clone(),
                                }
                            })
                    }
                }
                (Action::Join { view: name }, None) => {
                    let session = (lock(&self.shared.views))
                        .get(&name)
                        .and_then(Weak::upgrade);
                    match session {
                        Some(session) => {
                            self.joined = Some((session, name));
                            Ok(Reply::Joined)
                        }
                        None => Err(Error::new("RuntimeView")),
                    }
                }
                (Action::Activity { paths }, _) => {
                    if paths.len() > 128 {
                        return Err(Error::new("ProjectionLimit"));
                    }
                    let busy = paths
                        .into_iter()
                        .map(|path| {
                            let path = PathBuf::from(OsString::from_vec(path));
                            match self
                                .shared
                                .registry
                                .read(&path, lh_core::projection::Read::Busy)?
                            {
                                lh_core::projection::Reply::Busy(busy) => Ok(busy),
                                _ => Err(Error::new("ProjectionReply")),
                            }
                        })
                        .collect::<Result<Vec<_>>>()?;
                    Ok(Reply::Activity(busy))
                }
                (_, None) => Err(Error::new(Error::RUNTIME_PROTOCOL)),
                (Action::Write { fragment }, Some((session, _))) => {
                    write_part(&session, &mut self.editor, fragment)
                }
                (action, Some((session, client))) => {
                    if let Action::Watch { since, .. } = &action {
                        if self.watch_wake.is_none() {
                            self.watch_wake = Some(session.signal.watch()?);
                        }
                        let wake = self.watch_wake.as_ref().expect("registered watch");
                        let clock = Clock::default();
                        let end = clock.now() + WATCH;
                        while session.signal.version() <= *since
                            && !self.shared.stopping.load(Ordering::Acquire)
                            && (lock(&self.shared.views)).contains_key(&client)
                        {
                            let left = end.saturating_duration_since(clock.now());
                            // An incoming command interrupts a watch on this same
                            // socket. Reply in FIFO order; never interpret input
                            // here or retry an action. This also notices detach.
                            if left.is_zero() || wake.wait(Some(stream.as_raw_fd()), Some(left)) {
                                break;
                            }
                        }
                    }
                    command_reply(self.shared, &session, &client, action)
                }
            }
        }
    }
}
/// One connection owns at most16MiB of editor decoding scratch. No partial
/// upload reaches the engine or survives a failed part/disconnected socket.
fn write_part(
    session: &Arc<Session>,
    assembly: &mut lh_core::projection::Assembly,
    fragment: lh_core::projection::Fragment,
) -> Result<Reply> {
    let revision = fragment.revision;
    let end = fragment.source.end;
    let messages = fragment.index;
    if fragment.source.start != 0 || fragment.source.slot != 0 {
        *assembly = Default::default();
        return Err(Error::new("ProjectionFragment"));
    }
    match assembly.push(fragment) {
        Ok(Some(lh_host::client::Change::Edit {
            entries,
            instructions,
        })) => session
            .edit(lh_host::client::Edit {
                revision,
                end,
                messages,
                entries,
                instructions,
            })
            .map(|range| Reply::Settled(Some(range))),
        Ok(Some(lh_host::client::Change::Frame {
            base,
            now,
            launch,
            draft,
        })) => session
            .reframe(Box::new(lh_host::client::Reframe {
                revision,
                end,
                base,
                now,
                launch: *launch,
                draft,
            }))
            .map(Reply::Settled),
        Ok(Some(lh_host::client::Change::Preview { frame, cost, media })) => session
            .read(lh_core::projection::Read::Preview {
                revision,
                end,
                frame,
                cost,
                media,
            })
            .map(Reply::Read),
        Ok(None) => Ok(Reply::Accepted(true)),
        Err(error) => {
            *assembly = Default::default();
            Err(error)
        }
    }
}
/// One command of an opened or joined view.
fn command_reply(
    shared: &Arc<Shared>,
    session: &Arc<Session>,
    client: &str,
    action: Action,
) -> Result<Reply> {
    let registry = &shared.registry;
    match action {
        #[cfg(any(test, feature = "testing"))]
        Action::Fixture { records } => session
            .fixture(records)
            .map(|range| Reply::Settled(Some(range))),
        Action::Receive => session.receive(client).map(|()| Reply::Accepted(true)),
        Action::Read { request } => session.read(request).map(Reply::Read),
        Action::ChildFacts { names } => registry.child_facts(session, &names).map(Reply::Read),
        Action::Admit {
            key,
            admit,
            returned,
            launch,
        } => {
            session.acknowledge(client, returned)?;
            session
                .admit_key_report(client, key, admit, &launch)
                .map(|reply| match reply {
                    AdmitReply::Admitted(admission) => Reply::Admitted(admission),
                    AdmitReply::Refused(failure) => Reply::Refused(failure),
                })
        }
        Action::Status {
            returned,
            warnings,
            claim,
        } => registry
            .status(session, client, returned, warnings, claim)
            .map(|(_, status)| Reply::Status(status)),
        Action::Watch {
            since: _,
            returned,
            warnings,
            claim,
        } => {
            let viewing = || (lock(&shared.views)).contains_key(client);
            if !viewing() {
                return Err(Error::new("RuntimeView"));
            }
            registry
                .status(session, client, returned, warnings, claim)
                .map(|(version, status)| Reply::Changed { version, status })
        }
        // A change the runtime did not make, such as a view's own write to
        // the log: every watch of the session reads it.
        Action::Wake => {
            // External idle writes become visible only after the sole owner
            // validates and applies them; never authorize physical EOF.
            if session.busy().is_none() {
                session.read(lh_core::projection::Read::Facts)?;
            }
            session.signal.bump();
            Ok(Reply::Accepted(true))
        }
        Action::Acknowledge { through } => session
            .acknowledge(client, through)
            .map(|()| Reply::Accepted(true)),
        Action::Rewind { seen, count } => session
            .rewind(seen, count)
            .map(|(start, end, prompt)| Reply::Rewound { start, end, prompt }),
        Action::Settle {
            expected,
            base,
            now,
            effort,
        } => session
            .settle(expected, base.as_ref(), &now, effort)
            .map(Reply::Settled),
        Action::Answer { run, id, approval } => {
            Ok(Reply::Accepted(registry.answer(session, run, id, approval)))
        }
        Action::Stop { run } => Ok(Reply::Stop(registry.stop(session, run))),
        Action::SendNow { run } => Ok(Reply::Accepted(registry.send_now(session, run))),
        Action::Attach { .. }
        | Action::Open { .. }
        | Action::Join { .. }
        | Action::Write { .. }
        | Action::Activity { .. } => Err(Error::new(Error::RUNTIME_PROTOCOL)),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::Task;
    use crate::test_support::{config_at, never_executed};
    use crate::testing::{aimed, prompt, scripted};
    use lh_core::authority::Question;
    use lh_core::error::Fact;
    use lh_core::{policy::Approval, record::Outcome};
    use lh_host::client::{
        Client, STARTS, Status, Stop, check_socket, connect, detached, lock_name, remote_error,
        retry_startup, socket_path, startup_available, startup_error,
    };
    use lh_host::config::Config;
    use lh_host::file::Open;
    use lh_host::socket::peer;
    use lh_testkit::{HANG, Peer, call, chat, response, tempdir};
    use serde_json::json;
    use std::os::unix::fs::symlink;
    use std::{
        fs,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt, net::UnixListener},
    };

    fn identity() -> Identity {
        Identity::current().unwrap()
    }
    /// A client of the session at `path`, under `sessions`.
    fn open(cfg: &Config, path: &Path, sessions: &Path) -> Client {
        Client::open(cfg, path, sessions, None, Clock::test(None), crate::START).unwrap()
    }
    /// A runtime serving `root`, once it is ready.
    fn served(root: &Path) -> thread::JoinHandle<Result<()>> {
        let root = root.to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        join
    }
    /// A created sessions directory under `root`, and its session "one".
    fn one_session(root: &Path) -> (PathBuf, PathBuf) {
        let sessions = root.join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        (sessions, path)
    }
    /// The configuration under `root` aimed at `peer`'s chat endpoint.
    fn aimed_at(root: &Path, peer: &Peer) -> Config {
        config_at(root, &format!("{}/chat/completions", peer.url))
    }
    /// The value `ready` yields, waiting at most the hang bound.
    fn spin<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
        let clock = Clock::default();
        let end = clock.now() + HANG;
        loop {
            if let Some(value) = ready() {
                return value;
            }
            assert!(clock.now() < end, "{what}");
            thread::yield_now();
        }
    }
    /// The first question `client` polls.
    fn asked(client: &Client) -> Question {
        spin("question was not published", || {
            client.status(true).unwrap().questions.into_iter().next()
        })
    }
    /// The claiming status `client` polls once its session is idle.
    fn idle(client: &Client, what: &str) -> Status {
        spin(what, || {
            Some(client.status(true).unwrap()).filter(|s| s.busy.is_none())
        })
    }
    /// Joins the runtime at `root` once it removed its socket.
    fn exited(root: &Path, join: thread::JoinHandle<Result<()>>) {
        let gone = || (!socket_path(root).unwrap().exists()).then_some(());
        spin("authority did not exit", gone);
        join.join().unwrap().unwrap();
    }
    /// The authority lock `name` under `root`, held.
    fn held(root: &Path, name: &str) -> fs::File {
        let lock = Directory::open(root)
            .unwrap()
            .file(name, Open::Either)
            .unwrap();
        assert!(file::lock(&lock).unwrap());
        lock
    }
    /// Whether `root`'s authority lock is free.
    fn free(root: &Path) -> bool {
        let lock = Directory::open(root)
            .unwrap()
            .file(&lock_name(), Open::Either)
            .unwrap();
        let free = file::lock(&lock).unwrap();
        file::unlock(&lock);
        free
    }
    fn opening(path: &Path, sessions: &Path) -> Action {
        let (path, sessions) = (path.as_os_str().as_bytes(), sessions.as_os_str().as_bytes());
        Action::Open {
            path: path.into(),
            sessions: sessions.into(),
            name: None,
        }
    }
    /// The user messages the session at `path` logged.
    fn users(path: &Path) -> Vec<String> {
        let records = lh_testkit::records(&path.join("conversation.jsonl"));
        let user = |r: &serde_json::Value| r["type"] == "message" && r["message"]["role"] == "user";
        let texts = records.iter().filter(|r| user(r));
        texts
            .map(|r| r["message"]["content"].as_str().unwrap().to_owned())
            .collect()
    }
    /// The user messages of the model request `body`.
    fn sent_users(body: &[u8]) -> Vec<String> {
        let body: serde_json::Value = serde_json::from_slice(body).unwrap();
        let messages = body["messages"].as_array().unwrap().iter();
        let users = messages.filter(|m| m["role"] == "user");
        users
            .map(|m| m["content"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn accept_resource_errors_suspend_only_the_listener_until_the_retry_deadline() {
        let clock = Clock::test(None);
        assert_eq!(accept_wait(None, clock.now(), None), (true, None));
        let maintenance = Duration::from_millis(7);
        for code in [libc::EMFILE, libc::ENFILE, libc::ENOMEM, libc::ENOBUFS] {
            let retry = accept_retry(&io::Error::from_raw_os_error(code), clock.now());
            let wait = |due| accept_wait(retry, clock.now(), due);
            assert_eq!(wait(None), (false, Some(ACCEPT_RETRY)));
            assert_eq!(wait(Some(maintenance)), (false, Some(maintenance)));
            assert_eq!(wait(Some(SHUTDOWN)), (false, Some(ACCEPT_RETRY)));
            clock.advance(ACCEPT_RETRY / 2);
            assert_eq!(wait(None), (false, Some(ACCEPT_RETRY / 2)));
            clock.advance(ACCEPT_RETRY / 2);
            assert_eq!(wait(None), (true, None));
            assert_eq!(wait(Some(maintenance)), (true, Some(maintenance)));
        }
        for code in [libc::EAGAIN, libc::EINTR, libc::ECONNABORTED, libc::EINVAL] {
            assert!(accept_retry(&io::Error::from_raw_os_error(code), clock.now()).is_none());
        }
    }

    #[test]
    fn editor_upload_is_bounded_complete_and_revision_fenced() {
        use lh_core::{
            conversation::{Message, Role},
            projection::{self, ASSEMBLY_BYTES, Assembly, FRAGMENT_BYTES, Fragment, Source},
            record::{Entry, Frame, Header, Record},
        };
        let tmp = lh_testkit::tempdir();
        let path = tmp.path().join("session");
        let (mut log, _) = lh_host::session::Session::open(&path).unwrap();
        let environment = vec!["/bin/sh".into(), "-c".into()].try_into().unwrap();
        log.start(
            Header {
                environment,
                created_ms: 0,
            },
            Frame {
                endpoint: "http://127.0.0.1:1/model".into(),
                wire: lh_core::wire::Wire::ChatCompletions,
                model: "fixture".into(),
                instructions: "private rules".into(),
                tools: Vec::new(),
                effort: None,
                max_tokens: None,
                extra_body: None,
                cache_ttl: None,
            },
        )
        .unwrap();
        let message = Message::text(Role::User, "unchanged original".into());
        log.append(Record::Message {
            input: None,
            message,
        })
        .unwrap();
        let original_end = log.bytes();
        drop(log);
        let owner = Session::new(path.clone(), tmp.path().to_owned(), Clock::test(None));
        let facts = || {
            let reply = owner.read(projection::Read::Facts).unwrap();
            let projection::Reply::Facts(facts) = reply else {
                panic!("facts")
            };
            facts
        };
        let log_len = || {
            fs::metadata(path.join(lh_host::session::LOG))
                .unwrap()
                .len()
        };
        let facts0 = facts();
        // A valid Edit larger than one 8MiB transport frame, not a new limit:
        // nine answers, each within the 1MiB text limit.
        let added = 9;
        let answer = || {
            Entry::New(Box::new(Message::text(
                Role::Assistant,
                "é".repeat(500_000),
            )))
        };
        let mut entries = vec![Entry::Keep(0), Entry::Keep(1)];
        entries.extend((0..added).map(|_| answer()));
        let edit = lh_host::client::Change::Edit {
            entries: Some(entries),
            instructions: Some("atomic editor rules".into()),
        };
        let encoded = json::encode(&edit, ASSEMBLY_BYTES).unwrap();
        assert!(encoded.len() > FRAME && encoded.len() < ASSEMBLY_BYTES);
        // Deliberately split the first multibyte scalar, then retain full
        // 64KiB parts. Each envelope must preserve bytes, not decode UTF-8.
        let split = encoded.iter().position(|&byte| byte == 0xc3).unwrap() + 1;
        assert!(split < FRAGMENT_BYTES);
        assert_eq!(&encoded[split - 1..=split], "é".as_bytes());
        assert!(std::str::from_utf8(&encoded[..split]).is_err());
        let offsets = std::iter::once(0).chain((split..encoded.len()).step_by(FRAGMENT_BYTES));
        let mut assembly = Assembly::default();
        let make = |offset: usize| {
            let end = if offset == 0 {
                split
            } else {
                (offset + FRAGMENT_BYTES).min(encoded.len())
            };
            Fragment {
                revision: facts0.revision,
                index: facts0.messages,
                source: Source {
                    start: 0,
                    end: facts0.end,
                    slot: 0,
                },
                offset: offset as u64,
                bytes: encoded[offset..end].to_vec(),
                next: (end < encoded.len()).then_some(end as u64),
            }
        };
        let round_trip = |fragment: Fragment| {
            let wire = json::encode(
                &Action::Write {
                    fragment: fragment.clone(),
                },
                FRAME,
            )
            .unwrap();
            assert!(std::str::from_utf8(&wire).unwrap().contains("\"bytes\":\""));
            let Action::Write { fragment: decoded } = json::parse(&wire).unwrap() else {
                panic!("upload envelope");
            };
            assert_eq!(decoded, fragment);
            decoded
        };
        // Wire decoding enforces the per-fragment bound before staging.
        let mut oversized = serde_json::to_value(Action::Write { fragment: make(0) }).unwrap();
        oversized["fragment"]["bytes"] =
            lh_core::base64::encode(&vec![0; FRAGMENT_BYTES + 1]).into();
        assert!(json::parse::<Action>(&json::encode(&oversized, FRAME).unwrap()).is_err());
        // Every malformed continuation releases staging without a partial edit.
        type Corrupt = fn(&mut Fragment);
        let fences: [(&str, Corrupt, &str); 6] = [
            ("revision", |bad| bad.revision[0] ^= 1, "ProjectionChanged"),
            ("index", |bad| bad.index += 1, "ProjectionChanged"),
            ("source", |bad| bad.source.end += 1, "ProjectionChanged"),
            // A self-consistent fragment at the wrong seam.
            (
                "offset",
                |bad| (bad.offset, bad.next) = (bad.offset + 1, bad.next.map(|n| n + 1)),
                "ProjectionChanged",
            ),
            (
                "next",
                |bad| bad.next = Some(bad.offset),
                "ProjectionFragment",
            ),
            (
                "limit",
                |bad| {
                    bad.offset = ASSEMBLY_BYTES as u64;
                    bad.next = Some(bad.offset + bad.bytes.len() as u64);
                },
                "ProjectionFragment",
            ),
        ];
        for (field, corrupt, expected) in fences {
            let first = write_part(&owner, &mut assembly, round_trip(make(0))).unwrap();
            assert!(matches!(first, Reply::Accepted(true)));
            let mut bad = make(split);
            corrupt(&mut bad);
            let refused = write_part(&owner, &mut assembly, round_trip(bad));
            assert_eq!(refused.err().unwrap().name(), expected, "{field} fence");
        }
        assert_eq!(log_len(), original_end);
        for offset in offsets.clone() {
            let part = round_trip(make(offset));
            let complete = part.next.is_none();
            let reply = write_part(&owner, &mut assembly, part).unwrap();
            if complete {
                let Reply::Settled(Some((start, end))) = reply else {
                    panic!("completed Edit")
                };
                assert_eq!(start, original_end);
                assert!(end > original_end);
            } else {
                assert!(matches!(reply, Reply::Accepted(true)));
                assert_eq!(log_len(), original_end);
            }
        }
        let after = facts();
        assert_eq!((after.messages, after.prompts), (2 + added as u64, 1));
        // Replaying the completed upload cannot reapply it against a new fold.
        for offset in offsets {
            let part = round_trip(make(offset));
            let complete = part.next.is_none();
            let reply = write_part(&owner, &mut assembly, part);
            if complete {
                assert_eq!(reply.err().unwrap().name(), "SessionChanged");
            } else {
                assert!(reply.is_ok());
            }
        }
        let replayed = facts();
        assert_eq!(
            (replayed.end, replayed.revision, replayed.messages),
            (after.end, after.revision, after.messages)
        );
    }
    #[test]
    fn an_owned_bind_before_chmod_window_is_retried_without_connecting_or_launching() {
        let tmp = tempdir();
        let held = held(tmp.path(), &lock_name());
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
        let fixture = "transport::tests::detached_child_fixture";
        command
            .args(["--exact", fixture, "--test-threads=1"])
            .env_clear();
        command
            .env("HOME", tmp.path())
            .env("LH_TEST_RUNTIME_SESSION", &result);
        for (name, dir) in [("CONFIG", "config"), ("STATE", "state"), ("CACHE", "cache")] {
            command.env(format!("XDG_{name}_HOME"), tmp.path().join(dir));
        }
        command.current_dir(tmp.path()).stdin(Stdio::null());
        command.stdout(Stdio::null()).stderr(Stdio::null());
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
        let peer = Peer::start(vec![never_executed("asked")]);
        let cfg = aimed_at(tmp.path(), &peer);
        let interrupted = Arc::new(lh_host::cancel::Flag::new(false));
        let (flag, root) = (interrupted.clone(), tmp.path().to_owned());
        let (ready, receive) = mpsc::sync_channel(1);
        let wake = Wake::new().unwrap();
        let poke = wake.clone();
        let (done, completed) = mpsc::sync_channel(1);
        let join = thread::spawn(move || {
            let _ = done.send(serve_until(
                &root,
                Some(ready),
                Clock::test(None),
                &flag,
                wake,
            ));
        });
        receive.recv_timeout(HANG).unwrap();
        let (sessions, path) = (tmp.path().join("sessions"), tmp.path().join("sessions/one"));
        let client = open(&cfg, &path, &sessions);
        prompt(&client, "initial", Some(0)).unwrap();
        asked(&client);
        prompt(&client, "queued\nnever executed", None).unwrap();
        // A private flag avoids changing the unit suite's process-wide signal
        // handlers. Production passes the flag installed by cancel::Signals.
        interrupted.store(true, Ordering::Release);
        poke.poke();
        let error = completed.recv_timeout(HANG).unwrap().unwrap_err();
        join.join().unwrap();
        assert_eq!(error.name(), "RuntimeInterrupted");
        assert!(!socket_path(tmp.path()).unwrap().exists());
        assert!(
            free(tmp.path()),
            "authority must be released only after cleanup"
        );
        let records = lh_testkit::records(&path.join("conversation.jsonl"));
        assert!(
            records
                .iter()
                .any(|r| r["type"] == "done" && r["error"] == "Cancelled")
        );
        let queued = |r: &serde_json::Value| r["message"]["content"] == "queued\nnever executed";
        assert!(!records.iter().any(|r| r["type"] == "message" && queued(r)));
        assert_eq!(
            peer.finish().len(),
            1,
            "shutdown must not start another model request"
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
    fn another_build_has_its_own_name_and_is_refused_before_open() {
        let executable = Identity {
            path: b"/synthetic/executable".to_vec(),
            digest: [1; 32],
        };
        let mut greeting = Greeting {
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
        // Another build: its own socket and lock, and refused should it
        // answer on this build's name. No protocol number separates builds.
        greeting.executable.digest[0] ^= 1;
        let other = &greeting.executable;
        assert_ne!(other.socket_name(), executable.socket_name());
        assert_ne!(other.lock_name(), executable.lock_name());
        let refused = matches(&greeting, &executable).unwrap_err();
        assert_eq!(refused.name(), "RuntimeIdentity");
    }
    #[test]
    fn an_idle_frame_wait_has_no_deadline_then_reads_the_next_command() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let observed = reader.try_clone().unwrap();
        observed
            .set_read_timeout(Some(Duration::from_millis(1)))
            .unwrap();
        let (sent, received) = mpsc::sync_channel(1);
        let join = thread::spawn(move || sent.send(incoming(&mut reader, None)).unwrap());
        // The idle reader blocks with no timeout at all, not a long one.
        spin("idle reader did not enter its wait", || {
            observed.read_timeout().unwrap().is_none().then_some(())
        });
        assert!(matches!(
            received.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        let body = br#"{"incarnation":"synthetic","id":1,"action":{"action":"stop","run":1}}"#;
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
    fn a_handshake_or_partial_frame_has_one_absolute_deadline() {
        let wait = Duration::from_millis(50);
        for bytes in [Vec::new(), vec![0], vec![0, 0, 0, 2, b'x']] {
            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            writer.write_all(&bytes).unwrap();
            let clock = Clock::default();
            let start = clock.now();
            let error = incoming(&mut reader, Some(wait)).unwrap_err();
            assert_eq!(error.name(), "Timeout");
            let waited = clock.since(start);
            assert!(waited >= wait && waited < WAIT, "{waited:?}");
        }
    }
    #[test]
    fn an_idle_wait_ends_on_peer_eof_or_authority_stop() {
        let (writer, mut reader) = UnixStream::pair().unwrap();
        drop(writer);
        assert!(incoming(&mut reader, None).unwrap().is_none());
        // A stop shuts the socket under its idle reader.
        let (_writer, mut reader) = UnixStream::pair().unwrap();
        let closing = reader.try_clone().unwrap();
        let join = thread::spawn(move || incoming(&mut reader, None));
        closing.shutdown(std::net::Shutdown::Both).unwrap();
        assert!(join.join().unwrap().unwrap().is_none());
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
        let held = held(tmp.path(), &older.lock_name());
        let listener = UnixListener::bind(&theirs).unwrap();
        assert!(startup_available(tmp.path(), &ours, None, 0).unwrap());
        assert!(!startup_available(tmp.path(), &older, None, 0).unwrap());
        // The upgrade path: this build starts its own runtime beside it.
        let join = served(tmp.path());
        let (sessions, path) = one_session(tmp.path());
        let mut connection = connect(tmp.path(), &Clock::test(None), crate::START).unwrap();
        let opened = connection.call(opening(&path, &sessions)).unwrap();
        assert!(matches!(opened, Reply::Opened { busy: None, .. }));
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
        let available = |exited, starts| startup_available(tmp.path(), &identity(), exited, starts);
        assert!(available(None, 0).unwrap());
        assert!(!available(Some(&exited), 1).unwrap());
        exited.store(true, Ordering::Release);
        let held = held(tmp.path(), &lock_name());
        assert!(!available(Some(&exited), 1).unwrap());
        file::unlock(&held);
        assert!(available(Some(&exited), 1).unwrap());
        assert!(!available(Some(&exited), STARTS).unwrap());
    }
    #[test]
    fn startup_retries_only_discovery_failures_and_known_refusals_keep_static_names() {
        for name in ["FileNotFound", "RuntimeEof", "BrokenPipe"] {
            assert!(retry_startup(&Error::new(name)));
        }
        for code in [libc::ECONNREFUSED, libc::ECONNRESET] {
            assert!(retry_startup(&Error::from(io::Error::from_raw_os_error(
                code
            ))));
        }
        let refusals = ["RuntimeIdentity", "RuntimeProtocol", "RuntimeAmbiguous"];
        for name in refusals
            .into_iter()
            .chain(["RuntimeClientLimit", "Timeout"])
        {
            assert!(!retry_startup(&Error::new(name)));
        }
        for name in ["RuntimeClientLimit", "RuntimeIdentity", "RuntimeProtocol"] {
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
            let error = incoming(&mut reader, Some(WAIT)).unwrap_err();
            assert_eq!(error.name(), "RuntimeFrameLimit");
        }
        let duplicate = br#"{"incarnation":"x","id":1,"id":1,"action":{"action":"stop","run":1}}"#;
        assert!(json::parse::<Command>(duplicate).is_err());
    }
    #[test]
    fn socket_path_bound_and_canonical_aliases_are_explicit() {
        assert!(socket(Path::new(&format!("/{}", "a".repeat(104))), &identity()).is_err());
        let tmp = tempdir();
        let actual = tmp.path().join("actual");
        file::create_dir(&actual).unwrap();
        let alias = tmp.path().join("alias");
        symlink(&actual, &alias).unwrap();
        let resolved = canonical(&alias.join("missing/session")).unwrap();
        assert_eq!(resolved, actual.join("missing/session"));
        let path = socket_path(tmp.path()).unwrap();
        fs::write(&path, b"not a socket").unwrap();
        assert_eq!(check_socket(&path).unwrap_err().name(), "UnsafePermissions");
        assert!(path.exists(), "unsafe artifacts must never be cleaned up");
    }
    #[test]
    fn blocked_cleanup_holds_idle_exit_and_shutdown_until_drained_or_deadline() {
        for timeout in [None, Some(false), Some(true)] {
            let tmp = tempdir();
            let (sessions, _) = one_session(tmp.path());
            let model = Clock::test(None);
            // Only the shutdown deadline is driven by hand; an idle exit
            // lingers in real time.
            let lifecycle = match timeout {
                Some(true) => Clock::test(None),
                _ => Clock::default(),
            };
            let wake = Wake::new().unwrap();
            let reaper =
                super::super::reaper::Reaper::new(Clock::test(None), Some(wake.clone())).unwrap();
            let registry = Registry::with_reaper(
                Some(sessions.clone()),
                model.clone(),
                true,
                reaper.clone(),
                wake.clone(),
            )
            .unwrap();
            let (entered, release) = reaper.pause();
            let servers = Arc::new(lh_host::mcp::Servers::new(model.clone()));
            reaper.try_retire(&servers).unwrap();
            entered.recv_timeout(HANG).unwrap();
            let interrupted = Arc::new(lh_host::cancel::Flag::new(false));
            let (root, serving) = (tmp.path().to_owned(), registry.clone());
            let (stopping, timer) = (interrupted.clone(), lifecycle.clone());
            let (ready, receive) = mpsc::sync_channel(1);
            let join = thread::spawn(move || {
                serve_with_registry(&root, Some(ready), &stopping, timer, serving)
            });
            receive.recv_timeout(HANG).unwrap();
            let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
            let client = open(&cfg, &sessions.join("idle"), &sessions);
            assert!(client.status(true).unwrap().busy.is_none());
            drop(client);
            spin("idle owner was not retired off-loop", || {
                registry.snapshot().is_empty().then_some(())
            });
            assert!(
                !join.is_finished(),
                "normal exit must include cleanup completion"
            );
            assert!(socket_path(tmp.path()).unwrap().exists());
            match timeout {
                None => release.send(()).unwrap(),
                Some(deadline) => {
                    interrupted.store(true, Ordering::Release);
                    wake.poke();
                    spin(
                        "authority missed interruption while cleanup blocked",
                        || registry.stopping().then_some(()),
                    );
                    assert!(
                        !join.is_finished(),
                        "finished shutdown workers do not imply reaper idle"
                    );
                    if deadline {
                        lifecycle.advance(SHUTDOWN + Duration::from_millis(1));
                        wake.poke();
                    } else {
                        release.send(()).unwrap();
                    }
                }
            }
            spin("authority did not finish cleanup/deadline handling", || {
                join.is_finished().then_some(())
            });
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
            let wall = model.wall_ms();
            assert_eq!(
                wall,
                lh_host::clock::TEST_START_MS,
                "lifecycle time must not move model time"
            );
            assert!(!socket_path(tmp.path()).unwrap().exists());
        }
    }
    #[test]
    fn one_flock_winner_owns_stale_cleanup_and_closing_last_view_reaps_authority() {
        let tmp = tempdir();
        // A dead private socket is recoverable only by the flock winner.
        let socket = socket_path(tmp.path()).unwrap();
        drop(UnixListener::bind(&socket).unwrap());
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o755)).unwrap();
        let held = held(tmp.path(), &lock_name());
        serve(tmp.path(), None, Clock::test(None)).unwrap();
        assert!(socket.exists(), "loser must not remove the socket");
        file::unlock(&held);
        let join = served(tmp.path());
        let mut connection = connect(tmp.path(), &Clock::test(None), crate::START).unwrap();
        let (sessions, path) = one_session(tmp.path());
        let opened = connection.call(opening(&path, &sessions)).unwrap();
        assert!(matches!(opened, Reply::Opened { busy: None, .. }));
        drop(connection);
        // The authority exits after its last idle view.
        exited(tmp.path(), join);
    }
    #[test]
    fn open_protocol_preserves_raw_unix_bytes_even_without_filesystem_support() {
        let path = b"/root-\xff/sessions/session-\xfe".to_vec();
        let sessions = b"/root-\xff/sessions".to_vec();
        let action = Action::Open {
            path: path.clone(),
            sessions: sessions.clone(),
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
        assert_eq!((actual_path, actual_sessions), (path, sessions));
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
        assert!(sessions.to_str().is_none() && path.to_str().is_none());
        // Keep the config path UTF-8: this regression is specifically the
        // Open transport, not JSON configuration.
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let join = served(&root);
        let first = open(&cfg, &path, &sessions);
        let second = open(&cfg, &path, &sessions);
        assert_eq!((&first.session, &second.session), (&path, &path));
        assert_eq!(first.incarnation, second.incarnation);
        assert!(first.status(true).unwrap().busy.is_none());
        assert!(second.status(true).unwrap().busy.is_none());
        assert!(
            !path.exists(),
            "idle attachment must not create the session"
        );
        // Raw bytes still reach the same canonical path validation. A bad
        // field is refused before attachment, not replaced or decoded lossily.
        let mut connection = connect(&root, &Clock::test(None), crate::START).unwrap();
        for bad in [Vec::new(), b"invalid\0path".to_vec()] {
            let bad = PathBuf::from(OsString::from_vec(bad));
            for action in [opening(&bad, &sessions), opening(&path, &bad)] {
                let error = connection.call(action).err().unwrap();
                assert_eq!(error.name(), "InvalidPath");
            }
        }
        drop((connection, first, second));
        exited(&root, join);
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
                        stream.write_all(&never_executed("cancelled-ask")).unwrap();
                    } else {
                        // No final event, EOF, or natural completion: only
                        // cancellation permits the next request.
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 100000\r\n\r\n").unwrap();
                    }
                    arrived.send(index).unwrap();
                    lh_testkit::until_closed(stream, || {});
                } else {
                    arrived.send(index).unwrap();
                    released.recv_timeout(HANG).unwrap();
                    stream.write_all(&response(&chat(None))).unwrap();
                }
            });
            let mut cfg = aimed_at(tmp.path(), &peer);
            let (sessions, path) = one_session(tmp.path());
            let join = served(tmp.path());
            let mut client = open(&cfg, &path, &sessions);
            assert!(!client.send_now(0).unwrap());
            let first = prompt(&client, "initial", Some(0)).unwrap();
            assert_eq!(arrival.recv_timeout(HANG).unwrap(), 0);
            assert!(
                !client.send_now(first.run).unwrap(),
                "empty queue must not interrupt"
            );
            if approval {
                asked(&client);
            }
            cfg.profile.model = "next-idle-only".into();
            client.configure(&cfg).unwrap();
            let one = prompt(&client, "queued one\nfull text", None).unwrap();
            let two = prompt(&client, "queued two", None).unwrap();
            assert!(one.queued && two.queued);
            assert!(!client.send_now(first.run + 1).unwrap());
            // Accepted follow-up work must not reload the mutable config or use
            // the queueing view's next launch instead of the original one.
            fs::write(tmp.path().join("config.json"), b"invalid configuration").unwrap();
            assert!(client.send_now(first.run).unwrap());
            assert_eq!(arrival.recv_timeout(HANG).unwrap(), 1);
            let restarted = client.status(true).unwrap();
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
                restarted.queued.is_empty(),
                "all queued input enters the next request"
            );
            let cancelled = restarted.failure.as_ref().expect("the stopped run ended");
            let error = cancelled.error.as_deref();
            assert_eq!(
                (cancelled.run, error, cancelled.recorded),
                (first.run, Some("Cancelled"), true)
            );
            assert!(
                !client.send_now(first.run).unwrap(),
                "stale force-send cannot retarget"
            );
            assert_eq!(
                client.stop(first.run).unwrap(),
                Stop::Ended,
                "stale stop cannot retarget"
            );
            release.send(()).unwrap();
            let update = idle(&client, "forced follow-up did not finish");
            // The status names the last run that ended: the follow-up, not
            // the cancelled one before it.
            let finished = update.failure.as_ref().expect("the follow-up ended");
            assert_eq!((finished.run, finished.recorded), (next, true));
            assert_eq!(finished.outcome, Some(Outcome::Completed));
            assert!(update.returned.is_empty());
            drop(client);
            exited(tmp.path(), join);
            let requests = peer.finish();
            assert_eq!(requests.len(), 2);
            let body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
            assert_eq!(body["model"], "synthetic");
            let users = sent_users(&requests[1].body);
            assert_eq!(users, ["initial", "queued one\nfull text", "queued two"]);
        }
    }

    #[test]
    fn two_independent_views_share_approval_queue_disconnect_and_first_answer() {
        let tmp = tempdir();
        let peer = Peer::start(vec![never_executed("asked"), response(&chat(None))]);
        let mut cfg = aimed_at(tmp.path(), &peer);
        let (sessions, path) = one_session(tmp.path());
        let join = served(tmp.path());
        let first = open(&cfg, &path, &sessions);
        let receipt = prompt(&first, "initial", Some(0)).unwrap();
        let question = asked(&first);
        let (mut second, third) = (open(&cfg, &path, &sessions), open(&cfg, &path, &sessions));
        assert_eq!(first.incarnation, second.incarnation);
        assert_eq!(second.current_run(), Some(receipt.run));
        let old_launch = first.launch().clone();
        let changed = vec![("NEXT_IDLE_ONLY".into(), "changed".into())];
        cfg.variables = Arc::new(lh_host::executor::Variables::new(changed));
        second.configure(&cfg).unwrap();
        assert_ne!(second.launch().variables, old_launch.variables);
        let queued = prompt(&second, "queued\nfull multiline input", None).unwrap();
        assert!(queued.queued);
        assert_eq!(queued.run, receipt.run);
        let (ours, theirs) = (
            queued.prompt_receipt().unwrap(),
            receipt.prompt_receipt().unwrap(),
        );
        assert_eq!(ours.client, theirs.client);
        assert_ne!(ours.id, theirs.id);
        drop(first);
        let questions = second.status(true).unwrap().questions.len();
        assert_eq!(
            questions, 1,
            "disconnect must retain runtime's reply sender"
        );
        let answer = |run, approval| second.answer(run, question.id, approval).unwrap();
        assert!(!answer(receipt.run + 1, Approval::AllowOnce));
        assert_eq!(second.stop(receipt.run + 1).unwrap(), Stop::Ended);
        assert!(answer(receipt.run, Approval::Deny));
        assert!(!answer(receipt.run, Approval::AllowOnce));
        // The first answer settles the question for every view.
        let again = third
            .answer(receipt.run, question.id, Approval::Deny)
            .unwrap();
        assert!(!again, "the question is already answered");
        let update = spin("shared turn did not finish", || {
            let update = second.status(true).unwrap();
            let ended = update
                .failure
                .as_ref()
                .is_some_and(|end| end.run == receipt.run);
            ended.then_some(update)
        });
        let finished = update.failure.as_ref().unwrap();
        assert_eq!(finished.outcome, Some(Outcome::Completed));
        assert!(finished.error.is_none());
        assert!(update.returned.is_empty());
        assert!(!second.busy());
        drop((second, third));
        exited(tmp.path(), join);
        let requests = peer.finish();
        assert_eq!(requests.len(), 2, "views must not duplicate inference");
        let users = sent_users(&requests[1].body);
        assert!(users.contains(&"queued\nfull multiline input".to_owned()));
        let log = lh_testkit::records(&path.join("conversation.jsonl"));
        assert!(
            log.iter()
                .any(|r| r["type"] == "policy" && r["approval"] == "deny")
        );
    }
    #[test]
    fn explicit_prompt_targets_preserve_observed_idle_run_and_incarnation_after_poll() {
        let tmp = tempdir();
        // Call IDs are unique across this conversation, not just one turn.
        let replies = (0..2).flat_map(|index| {
            let ask = call(0, &format!("asked-{index}"), "printf never-executed");
            [response(&chat(Some(json!([ask])))), response(&chat(None))]
        });
        let peer = Peer::start(replies.collect());
        let cfg = aimed_at(tmp.path(), &peer);
        let (sessions, path) = one_session(tmp.path());
        let join = served(tmp.path());
        let first = open(&cfg, &path, &sessions);
        let second = open(&cfg, &path, &sessions);
        let observed_idle = second.current_run();
        assert_eq!(observed_idle, None);
        let incarnation = second.incarnation.clone();
        let refused = |text: &str, seen: Option<u64>, incarnation: &str, run: Option<u64>| {
            aimed(&second, text, seen, incarnation, run)
                .unwrap_err()
                .name()
        };
        let (mut seen, mut old_run) = (Some(0), None);
        for index in 0..2 {
            let initial = format!("initial-{index}");
            let accepted = aimed(&first, &initial, seen, &incarnation, None).unwrap();
            let asked = spin("target run did not ask", || {
                let update = first.status(true).unwrap();
                let asked = update.questions.into_iter().next();
                if asked.is_none() {
                    let failure = update.failure;
                    let ended = format!("target run ended before asking: {failure:?}");
                    assert_eq!(update.busy, Some(accepted.run), "{ended}");
                }
                asked
            });
            assert_eq!(asked.run, accepted.run);
            assert_eq!(asked.tool_call_id, format!("asked-{index}"));
            second.status(true).unwrap(); // refreshes the Client cache, not the caller's target
            let target = Some(accepted.run);
            assert_eq!(second.current_run(), target);
            let wrong = refused("wrong incarnation", None, "superseded-incarnation", target);
            assert_eq!(wrong, "RuntimeIncarnation");
            let delayed = refused("delayed idle", seen, &incarnation, observed_idle);
            assert_eq!(delayed, "RuntimeChanged");
            if let Some(old) = old_run {
                assert_ne!(old, accepted.run);
                let old = refused("delayed old run", None, &incarnation, Some(old));
                assert_eq!(old, "RuntimeChanged");
            }
            let text = format!("queued-{index}");
            let queued = aimed(&second, &text, None, &incarnation, target).unwrap();
            assert!(queued.queued);
            assert_eq!(queued.run, accepted.run);
            let receipt = queued.prompt_receipt().unwrap().clone();
            assert_eq!(second.status(true).unwrap().queued, [receipt]);
            assert!(first.answer(asked.run, asked.id, Approval::Deny).unwrap());
            let finished = idle(&second, "target run did not finish");
            assert!(finished.queued.is_empty());
            let ended = refused("finished target", None, &incarnation, target);
            assert_eq!(ended, "RuntimeChanged");
            (seen, old_run) = (finished.seen, target);
        }
        drop((first, second));
        exited(tmp.path(), join);
        assert_eq!(peer.finish().len(), 4);
        assert_eq!(
            users(&path),
            ["initial-0", "queued-0", "initial-1", "queued-1"]
        );
    }
    #[test]
    fn scripted_client_fences_own_output_refuses_busy_names_and_shares_actual_cancellation() {
        use lh_core::projection::{Follow, Item};
        let tmp = tempdir();
        let (arrived, arrival) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let peer = Peer::serve(3, move |n, stream| {
            if n != 0 {
                arrived.send(n).unwrap();
                released.recv_timeout(HANG).unwrap();
            }
            let ask = json!([call(0, "scripted-ask", "printf never-executed")]);
            let _ = stream.write_all(&response(&chat((n == 1).then_some(ask))));
        });
        let cfg = aimed_at(tmp.path(), &peer);
        let (sessions, path) = one_session(tmp.path());
        let join = served(tmp.path());
        let watcher = open(&cfg, &path, &sessions);
        let script = open(&cfg, &path, &sessions);
        let previous = prompt(&watcher, "previous run", Some(0)).unwrap();
        let update = idle(&watcher, "previous run did not finish");
        assert_eq!(update.ended.unwrap().run, previous.run);
        let before = update.seen;
        let task = |text: &str| Task::Prompt(text.into());
        let admitted = Some("admitted name");
        let admission = scripted(&script, task("scripted root"), before, admitted).unwrap();
        assert_eq!(admission.log_end, before);
        assert!(!admission.queued);
        assert_ne!(admission.run, previous.run);
        assert_eq!(arrival.recv_timeout(HANG).unwrap(), 1);
        let busy = scripted(&script, task("must not queue"), None, Some("refused name"));
        assert_eq!(busy.unwrap_err().name(), "SessionBusy");
        let stale = prompt(&watcher, "stale idle input", before);
        assert_eq!(stale.unwrap_err().name(), "RuntimeChanged");
        let observed = watcher.status(true).unwrap();
        assert_eq!(observed.busy, Some(admission.run));
        assert!(
            observed.queued.is_empty(),
            "refusals must not enqueue input"
        );
        let initial = script.status(true).unwrap();
        let older = initial
            .failure
            .is_none_or(|end| end.run != previous.run + 1);
        assert!(
            initial.ended.is_none() && older,
            "old completions must be fenced out"
        );
        release.send(()).unwrap();
        let (own, own_end) = spin("scripted root did not finish", || {
            let update = script.status(true).unwrap();
            assert!(update.questions.is_empty() && update.returned.is_empty());
            update.ended.map(|ended| (ended, update.seen))
        });
        assert_eq!(own.run, admission.run);
        assert_eq!(own.outcome, Some(Outcome::ApprovalRequired));
        assert!(own.recorded);
        assert!(own.done.is_none(), "durable Done comes only from the log");
        let read = script
            .follow(
                Follow {
                    log: admission.log_end.unwrap_or(0),
                    run: admission.run,
                    live: 0,
                    only: true,
                },
                own_end.unwrap(),
            )
            .unwrap();
        assert!(!read.more);
        assert_eq!(read.cursor.log, own_end.unwrap());
        let durable: Vec<_> = (read.items.into_iter())
            .filter_map(|item| match item {
                Item::Record {
                    record: lh_core::record::Record::Message { message, .. },
                    ..
                } => message.content.as_deref().map(str::to_owned),
                _ => None,
            })
            .collect();
        assert!(durable.iter().any(|text| text == "scripted root"));
        assert!(!durable.iter().any(|text| text == "previous run"));
        let history = lh_host::session::history(&path, &lh_host::cancel::Flag::new(false)).unwrap();
        assert_eq!(history.settings.unwrap().name.as_deref(), admitted);
        let cancelled = scripted(&script, task("cancelled scripted root"), own_end, None).unwrap();
        assert_eq!(arrival.recv_timeout(HANG).unwrap(), 2);
        assert_eq!(watcher.status(true).unwrap().busy, Some(cancelled.run));
        assert_eq!(watcher.stop(cancelled.run).unwrap(), Stop::Stopped);
        release.send(()).unwrap();
        let finished = spin("shared cancellation did not finish", || {
            script
                .status(true)
                .unwrap()
                .ended
                .filter(|end| end.run != own.run)
        });
        assert_eq!(finished.run, cancelled.run);
        assert_eq!(finished.error.as_deref(), Some("Cancelled"));
        drop((script, watcher));
        exited(tmp.path(), join);
        assert_eq!(peer.finish().len(), 3);
    }
    /// Waits until `client` is idle, asserting no poll offers input back,
    /// and that its own run completed.
    fn completed(client: &Client, what: &str) {
        let update = spin(what, || {
            let update = client.status(true).unwrap();
            assert!(
                update.returned.is_empty(),
                "attached origin retains recovery rights"
            );
            update.busy.is_none().then_some(update)
        });
        let ended = update.ended.expect("its own run ended");
        assert!(ended.recorded);
        assert_eq!(ended.outcome, Some(Outcome::Completed));
    }
    #[test]
    fn received_recovery_survives_poll_and_detach_until_explicit_delivery_ack() {
        for targeted in [false, true] {
            let tmp = tempdir();
            let ok = || response(&chat(None));
            let peer = Peer::start(vec![never_executed("held-approval"), ok(), ok()]);
            let cfg = aimed_at(tmp.path(), &peer);
            let (sessions, path) = one_session(tmp.path());
            let join = served(tmp.path());
            let first = open(&cfg, &path, &sessions);
            first.receive().unwrap();
            let active = prompt(&first, "active run", Some(0)).unwrap();
            asked(&first);
            let text = "receive only\nwhole recovered text\n";
            let receipt = prompt(&first, text, None).unwrap();
            assert!(receipt.queued);
            let input = receipt.prompt_receipt().unwrap();
            let history =
                lh_host::session::history(&path, &lh_host::cancel::Flag::new(false)).unwrap();
            let durable = history.inputs.get(input.input).unwrap();
            assert_eq!(durable.text.as_ref(), text);
            assert!(!durable.fenced);
            assert_eq!(first.stop(active.run).unwrap(), Stop::Stopped);
            let offered = idle(&first, "cancelled run did not finish");
            let ended = offered.ended.as_ref().expect("the original run ended");
            let error = ended.error.as_deref();
            assert_eq!(
                (ended.run, ended.recorded, error),
                (active.run, true, Some("Cancelled"))
            );
            assert_eq!(offered.returned.len(), 1);
            assert_eq!(&offered.returned[0].receipt, input);
            assert_eq!(offered.returned[0].text, text);
            assert!(
                first.status(true).unwrap().returned == offered.returned,
                "observation repeats the frozen offer until application"
            );
            let beyond = first.acknowledge(offered.returned[0].sequence + 1);
            assert_eq!(beyond.unwrap_err().name(), "RuntimeCursor");
            let second = open(&cfg, &path, &sessions);
            // The unacknowledged holder must not block independent work that
            // fits alongside its still-reserved full recovery text.
            scripted(
                &second,
                Task::Prompt("independent".into()),
                offered.seen,
                None,
            )
            .unwrap();
            completed(&second, "independent work did not finish");
            drop(first); // no delivery acknowledgment, despite two receives
            assert!(second.status(false).unwrap().returned.is_empty());
            let receiver = open(&cfg, &path, &sessions);
            receiver.receive().unwrap();
            let recovered = spin("orphaned recovery was lost on detach", || {
                assert!(
                    second.status(true).unwrap().returned.is_empty(),
                    "scripted polling must leave orphaned input to ordinary views"
                );
                Some(receiver.status(true).unwrap()).filter(|update| !update.returned.is_empty())
            });
            assert_eq!(recovered.returned.len(), 1);
            assert_eq!(&recovered.returned[0].receipt, input);
            assert_eq!(recovered.returned[0].text, text);
            let through = recovered.returned[0].sequence;
            // Represent complete foreground UI application, never socket output.
            receiver.acknowledge(through).unwrap();
            receiver.acknowledge(through).unwrap(); // frees once
            // The durable acknowledgment is itself a log change to observe.
            let seen = receiver.status(true).unwrap().seen;
            assert!(seen > recovered.seen);
            let after = "after actual delivery";
            let accepted = if targeted {
                aimed(&receiver, after, seen, &receiver.incarnation, None)
            } else {
                prompt(&receiver, after, seen)
            };
            assert!(!accepted.unwrap().queued);
            completed(&receiver, "post-delivery submit did not finish");
            drop((receiver, second));
            exited(tmp.path(), join);
            let requests = peer.finish().len();
            assert_eq!(requests, 3, "receiving recovery must not replay effects");
            assert_eq!(users(&path), ["active run", "independent", after]);
        }
    }
    #[test]
    fn full_transport_cap_returns_explicit_refusal_without_disclosing_identity_or_evicting_views() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let join = served(tmp.path());
        let (sessions, path) = (tmp.path().join("sessions"), tmp.path().join("sessions/one"));
        let clients: Vec<_> = (0..CLIENTS).map(|_| open(&cfg, &path, &sessions)).collect();
        // At the physical connection cap, a scripted follower must still work.
        // Zero due time forces FIFO Watch/Wake interruption without wall sleeps.
        let wake = Wake::new().unwrap();
        let watch = |since| {
            clients[0]
                .watch_serial(since, false, &wake, Duration::ZERO)
                .unwrap()
        };
        let (version, _) = watch(0);
        assert!(watch(version).1.busy.is_none());
        assert!(
            clients[0].status(false).unwrap().busy.is_none(),
            "Wake reply must be drained before the next command"
        );
        // No greeting or executable identity has been sent by this peer.
        let address = socket(tmp.path(), &identity()).unwrap();
        let mut stream = lh_host::socket::connect(&address, WAIT).unwrap();
        let refusal: serde_json::Value = read(&mut stream, WAIT).unwrap();
        assert_eq!(
            refusal,
            json!({"status":"refused", "value":"RuntimeClientLimit"})
        );
        assert!(incoming(&mut stream, Some(WAIT)).unwrap().is_none());
        // The real client must preserve the static refusal, not retry discovery
        // until it turns into RuntimeStartup or attempt an autostart.
        let excess = sessions.join("excess");
        let opened = Client::open(
            &cfg,
            &excess,
            &sessions,
            None,
            Clock::test(None),
            crate::START,
        );
        let error = opened.err().unwrap();
        assert_eq!(error.name(), "RuntimeClientLimit");
        assert!(error.facts().is_empty());
        assert!(!retry_startup(&error));
        for client in [&clients[0], &clients[CLIENTS - 1]] {
            assert!(client.status(true).unwrap().busy.is_none());
        }
        assert!(!excess.exists());
        drop((stream, clients));
        spin("capacity test authority did not exit", || {
            join.is_finished().then_some(())
        });
        join.join().unwrap().unwrap();
        assert!(!socket_path(tmp.path()).unwrap().exists());
    }
    #[test]
    fn attached_session_and_transport_caps_refuse_whole_without_evicting_views() {
        let tmp = tempdir();
        let sessions = tmp.path().join("sessions");
        let shared = Arc::new(Shared {
            root: tmp.path().to_owned(),
            registry: Registry::new(Some(sessions.clone()), Clock::test(None), true).unwrap(),
            transports: AtomicUsize::new(0),
            next_transport: AtomicU64::new(0),
            connections: Mutex::new(BTreeMap::new()),
            views: Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
            attached: AtomicBool::new(false),
        });
        let transports: Vec<_> = (0..CLIENTS).map(|_| shared.reserve().unwrap()).collect();
        assert!(shared.reserve().is_none());
        assert_eq!(shared.transports.load(Ordering::Acquire), CLIENTS);
        drop(transports);
        assert_eq!(shared.transports.load(Ordering::Acquire), 0);
        file::create_dir(&sessions).unwrap();
        let attach = |name: &str, view: &str| {
            shared.attach(sessions.join(name), sessions.clone(), view, None, false)
        };
        let views: Vec<_> = (0..SESSIONS)
            .map(|n| attach(&format!("s-{n}"), &format!("view-{n}")).unwrap())
            .collect();
        let refused = attach("excess", "excess").err().unwrap();
        assert_eq!(refused.name(), "RuntimeSessionLimit");
        assert_eq!(shared.registry.snapshot().len(), SESSIONS);
        let another = attach("s-0", "another").unwrap();
        assert!(Arc::ptr_eq(&another.session, &views[0].session));
    }
    #[test]
    fn a_watch_waits_on_its_own_connection_while_commands_are_served() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let cfg = aimed_at(tmp.path(), &peer);
        let (sessions, path) = one_session(tmp.path());
        let join = served(tmp.path());
        let client = open(&cfg, &path, &sessions);
        // A poll that meets the runtime's own maintenance holding the owner
        // skips loading recovery, and the next one loads it: a change. Watch
        // from a status that holds it, the log end it publishes.
        let (version, status) = spin("the session's recovery never loaded", || {
            let (version, status) = client.watch(0, true).unwrap();
            status.seen.is_some().then_some((version, status))
        });
        assert!(status.busy.is_none());
        let watcher = client.clone();
        let watch = thread::spawn(move || watcher.watch(version, true));
        let clock = Clock::default();
        let started = clock.now();
        for _ in 0..1000 {
            assert!(client.status(true).unwrap().busy.is_none());
        }
        assert!(clock.since(started) < HANG, "status calls waited");
        assert!(
            !watch.is_finished(),
            "an unchanged session answers no watch"
        );
        let receipt = prompt(&client, "hello", Some(0)).unwrap();
        let (mut since, mut status) = watch.join().unwrap().unwrap();
        assert!(since > version, "the admission answers the watch");
        let ended = spin("the run did not end", || {
            let ended = status.ended.clone().filter(|_| status.busy.is_none());
            if ended.is_none() {
                (since, status) = client.watch(since, true).unwrap();
            }
            ended
        });
        assert_eq!(ended.run, receipt.run);
        assert_eq!(ended.outcome, Some(Outcome::Completed));
        drop(client);
        exited(tmp.path(), join);
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn a_wake_answers_every_watch_of_the_session_and_a_closed_view_ends_its_watch() {
        let tmp = tempdir();
        let (sessions, path) = one_session(tmp.path());
        let join = served(tmp.path());
        let start = || connect(tmp.path(), &Clock::test(None), crate::START).unwrap();
        let mut commands = start();
        let Reply::Opened { view, .. } = commands.call(opening(&path, &sessions)).unwrap() else {
            panic!("not opened");
        };
        let mut watch = start();
        assert!(matches!(
            watch.call(Action::Join { view }).unwrap(),
            Reply::Joined
        ));
        let mut other = start();
        let opened = other.call(opening(&path, &sessions)).unwrap();
        assert!(matches!(opened, Reply::Opened { .. }));
        let watching = |watch: &mut lh_host::client::Connection, since| {
            let (returned, warnings, claim) = (0, 0, true);
            watch.call(Action::Watch {
                since,
                returned,
                warnings,
                claim,
            })
        };
        let changed = |reply: Result<Reply>| {
            let Reply::Changed { version, .. } = reply.unwrap() else {
                panic!("no status")
            };
            version
        };
        let version = changed(watching(&mut watch, 0));
        // Another view's wake answers the waiting watch with a newer version.
        let (mut watch, answered) = thread::scope(|scope| {
            let waiting = scope.spawn(move || {
                let reply = watching(&mut watch, version);
                (watch, reply)
            });
            assert!(matches!(
                other.call(Action::Wake).unwrap(),
                Reply::Accepted(true)
            ));
            waiting.join().unwrap()
        });
        let woken = changed(answered);
        assert!(woken > version);
        // A wake with no watch waiting answers the next one.
        assert!(matches!(
            commands.call(Action::Wake).unwrap(),
            Reply::Accepted(true)
        ));
        let version = changed(watching(&mut watch, woken));
        assert!(version > woken);
        // A view whose command connection closes ends the watch it left; the
        // watch names the newest version, so it waits rather than answers.
        let ended = thread::scope(|scope| {
            let waiting = scope.spawn(|| watching(&mut watch, version));
            drop(commands);
            waiting.join().unwrap()
        });
        assert_eq!(ended.err().unwrap().name(), "RuntimeView");
        drop((watch, other));
        join.join().unwrap().unwrap();
    }
}
