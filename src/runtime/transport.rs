//! Length-prefixed JSON over a private Unix socket: one thread per
//! connection, blocking reads with deadlines. A view's command connection is
//! answered command by command; its watch connection waits on the session's
//! version. Slow views never participate in engine callbacks.
use super::{owner::Session, reaper::Reaper, registry::Registry};
use lh_core::error::{Error, Result};
use lh_core::json;
use lh_host::{
    client::{
        Action, Command, FRAME, Greeting, GreetingReply, Identity, Reply, WAIT, WATCH, canonical,
        incoming, matches, read, socket, write,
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
    time::Duration,
};

const CLIENTS: usize = 64;
#[cfg(test)]
const SESSIONS: usize = 32;
const SHUTDOWN: Duration = Duration::from_secs(5);
/// How long an idle authority outlives its last connection, so a view that
/// lets go between requests and attaches again at once (serve's idle tick)
/// finds the same authority rather than racing its exit.
const LINGER: Duration = Duration::from_millis(250);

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
        self.shared
            .views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.client);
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
        self.views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(client.into(), Arc::downgrade(&session));
        Ok(View {
            session,
            client: client.into(),
            shared: self.clone(),
        })
    }
}
#[cfg(test)]
pub(super) fn serve(root: &Path, ready: Option<mpsc::SyncSender<()>>, clock: Clock) -> Result<()> {
    serve_until(
        root,
        ready,
        clock,
        &lh_host::cancel::Flag::new(false),
        Wake::new()?,
    )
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
                #[cfg(not(test))]
                {
                    // SAFETY: immediate process termination is intentional
                    // after the bounded cooperative cleanup deadline.
                    unsafe { libc::_exit(130) }
                }
                #[cfg(test)]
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
        wake.wait(Some(listener.as_raw_fd()), due);
    }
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
    let opener = file::random()?;
    // The view this connection opened, or the one it joined as its watch.
    let mut view: Option<View> = None;
    let mut joined: Option<(Arc<Session>, String)> = None;
    loop {
        // An opened view may stay idle indefinitely, including while its
        // editor is open; a stop closes the socket under it. A partial frame
        // still has one absolute deadline.
        let idle = view.is_some() || joined.is_some();
        let bytes = match incoming(&mut stream, (!idle).then_some(WAIT))? {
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
        let mutation = !matches!(
            command.action,
            Action::Status { .. } | Action::Watch { .. } | Action::Wake
        );
        let target = match (&view, &joined) {
            (Some(view), _) => Some((view.session.clone(), view.client.clone())),
            (None, Some((session, client))) => Some((session.clone(), client.clone())),
            (None, None) => None,
        };
        let result = if shared.stopping.load(Ordering::Acquire) && mutation {
            Err(Error::new("RuntimeStopping"))
        } else {
            match (command.action, target) {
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
                        shared
                            .attach(path, sessions, &opener, name)
                            .map(|attached| {
                                let busy = attached.session.busy();
                                view = Some(attached);
                                Reply::Opened {
                                    busy,
                                    view: opener.clone(),
                                }
                            })
                    }
                }
                (Action::Join { view: name }, None) => {
                    let session = (shared.views.lock().unwrap_or_else(|e| e.into_inner()))
                        .get(&name)
                        .and_then(Weak::upgrade);
                    match session {
                        Some(session) => {
                            joined = Some((session, name));
                            Ok(Reply::Joined)
                        }
                        None => Err(Error::new("RuntimeView")),
                    }
                }
                (_, None) => Err(Error::new(Error::RUNTIME_PROTOCOL)),
                (action, Some((session, client))) => {
                    command_reply(shared, &session, &client, command.id, action)
                }
            }
        };
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => Reply::Failed(error.name().into()),
        };
        write(&mut stream, &json::encode(&reply, FRAME)?)?;
    }
}
/// One command of an opened or joined view.
fn command_reply(
    shared: &Arc<Shared>,
    session: &Arc<Session>,
    client: &str,
    id: u64,
    action: Action,
) -> Result<Reply> {
    let registry = &shared.registry;
    match action {
        Action::Admit {
            admit,
            returned,
            launch,
        } => {
            session.acknowledge(client, returned)?;
            session
                .admit(client, id, admit, &launch)
                .map(Reply::Admitted)
        }
        Action::Status {
            returned,
            warnings,
            claim,
        } => registry
            .status(session, client, returned, warnings, claim)
            .map(|(_, status)| Reply::Status(status)),
        Action::Watch {
            since,
            returned,
            warnings,
            claim,
        } => {
            let viewing =
                || (shared.views.lock().unwrap_or_else(|e| e.into_inner())).contains_key(client);
            let stop = || shared.stopping.load(Ordering::Acquire) || !viewing();
            session.signal.wait(since, WATCH, &stop);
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
            session.signal.bump();
            Ok(Reply::Accepted(true))
        }
        Action::Acknowledge { through } => session
            .acknowledge(client, through)
            .map(|()| Reply::Accepted(true)),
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
        Action::Open { .. } | Action::Join { .. } => Err(Error::new(Error::RUNTIME_PROTOCOL)),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::testing::{aimed, prompt, scripted};
    use lh_core::error::Fact;
    use lh_core::{policy::Approval, record::Outcome};
    use lh_host::client::Client;
    use lh_host::client::{
        STARTS, check_socket, connect, detached, lock_name, remote_error, retry_startup,
        socket_path, startup_available, startup_error,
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
        lh_testkit::write(
            &config_path,
            lh_testkit::config(json!({
                "endpoint": format!("{}/chat/completions", peer.url), "model": "synthetic",
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
        let interrupted = Arc::new(lh_host::cancel::Flag::new(false));
        let flag = interrupted.clone();
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let (done, completed) = mpsc::sync_channel(1);
        let wake = Wake::new().unwrap();
        let poke = wake.clone();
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
        let sessions = tmp.path().join("sessions");
        let path = sessions.join("one");
        let client = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        prompt(&client, "initial", Some(0)).unwrap();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        loop {
            if !client.status(true).unwrap().questions.is_empty() {
                break;
            }
            assert!(clock.now() < end, "approval was not published");
            thread::yield_now();
        }
        prompt(&client, "queued\nnever executed", None).unwrap();
        // A private flag avoids changing the unit suite's process-wide signal
        // handlers. Production passes the flag installed by cancel::Signals.
        interrupted.store(true, Ordering::Release);
        poke.poke();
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
        let records = lh_testkit::records(&path.join("conversation.jsonl"));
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
        assert_eq!(
            matches(&greeting, &executable).unwrap_err().name(),
            "RuntimeIdentity"
        );
    }
    #[test]
    fn an_idle_frame_wait_has_no_deadline_then_reads_the_next_command() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let observed = reader.try_clone().unwrap();
        observed
            .set_read_timeout(Some(Duration::from_millis(1)))
            .unwrap();
        let (sent, received) = mpsc::sync_channel(1);
        let join = thread::spawn(move || {
            sent.send(incoming(&mut reader, None)).unwrap();
        });
        let clock = Clock::default();
        let end = clock.now() + HANG;
        // The idle reader blocks with no timeout at all, not a long one.
        while observed.read_timeout().unwrap().is_some() {
            assert!(clock.now() < end, "idle reader did not enter its wait");
            thread::yield_now();
        }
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
        let mut connection =
            connect(tmp.path(), &Clock::test(None), crate::runtime::START).unwrap();
        assert!(matches!(
            connection
                .call(Action::Open {
                    path: sessions.join("one").as_os_str().as_bytes().into(),
                    sessions: sessions.as_os_str().as_bytes().into(),
                    name: None
                })
                .unwrap(),
            Reply::Opened { busy: None, .. }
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
    fn startup_retries_only_discovery_failures_and_known_refusals_keep_static_names() {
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
            reaper
                .try_retire(&Arc::new(lh_host::mcp::Servers::new(model.clone())))
                .unwrap();
            entered.recv_timeout(HANG).unwrap();
            let interrupted = Arc::new(lh_host::cancel::Flag::new(false));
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
            lh_testkit::write(
                &config_path,
                lh_testkit::config(json!({
                    "endpoint": "http://127.0.0.1:1/chat/completions", "model": "synthetic",
                })),
            );
            let mut cfg = Config::load(&config_path, None).unwrap();
            cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
            let client = Client::open(
                &cfg,
                &sessions.join("idle"),
                &sessions,
                None,
                Clock::test(None),
                crate::runtime::START,
            )
            .unwrap();
            assert!(client.status(true).unwrap().busy.is_none());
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
            assert!(
                !join.is_finished(),
                "normal exit must include cleanup completion"
            );
            assert!(socket_path(tmp.path()).unwrap().exists());
            if let Some(deadline) = timeout {
                interrupted.store(true, Ordering::Release);
                wake.poke();
                while !registry.stopping() {
                    assert!(
                        guard_clock.now() < end,
                        "authority missed interruption while cleanup blocked"
                    );
                    thread::yield_now();
                }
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
        let mut connection =
            connect(tmp.path(), &Clock::test(None), crate::runtime::START).unwrap();
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        assert!(matches!(
            connection
                .call(Action::Open {
                    path: sessions.join("one").as_os_str().as_bytes().into(),
                    sessions: sessions.as_os_str().as_bytes().into(),
                    name: None
                })
                .unwrap(),
            Reply::Opened { busy: None, .. }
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
        // Keep the config path UTF-8: this regression is specifically the
        // Open transport, not JSON configuration.
        let config_path = tmp.path().join("config.json");
        lh_testkit::write(
            &config_path,
            lh_testkit::config(json!({
                "endpoint": "http://127.0.0.1:1/chat/completions", "model": "synthetic",
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
        let serving_root = root.clone();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&serving_root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let first = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        let second = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        assert_eq!(first.session, path);
        assert_eq!(second.session, path);
        assert_eq!(first.incarnation, second.incarnation);
        assert!(first.status(true).unwrap().busy.is_none());
        assert!(second.status(true).unwrap().busy.is_none());
        assert!(
            !path.exists(),
            "idle attachment must not create the session"
        );

        // Raw bytes still reach the same canonical path validation. A bad
        // field is refused before attachment, not replaced or decoded lossily.
        let mut connection = connect(&root, &Clock::test(None), crate::runtime::START).unwrap();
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
                    lh_testkit::until_closed(stream, || {});
                } else {
                    arrived.send(index).unwrap();
                    released.recv_timeout(HANG).unwrap();
                    stream.write_all(&response(&chat(None))).unwrap();
                }
            });
            let config_path = tmp.path().join("config.json");
            lh_testkit::write(
                &config_path,
                lh_testkit::config(json!({
                    "endpoint":format!("{}/chat/completions",peer.url), "model":"synthetic",
                })),
            );
            let mut cfg = Config::load(&config_path, None).unwrap();
            cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
            let sessions = tmp.path().join("sessions");
            file::create_dir(&sessions).unwrap();
            let path = sessions.join("one");
            let root = tmp.path().to_owned();
            let (ready, receive) = mpsc::sync_channel(1);
            let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
            receive.recv_timeout(HANG).unwrap();
            let mut client = Client::open(
                &cfg,
                &path,
                &sessions,
                None,
                Clock::test(None),
                crate::runtime::START,
            )
            .unwrap();
            assert!(!client.send_now(0).unwrap());
            let first = prompt(&client, "initial", Some(0)).unwrap();
            assert_eq!(arrival.recv_timeout(HANG).unwrap(), 0);
            assert!(
                !client.send_now(first.run).unwrap(),
                "empty queue must not interrupt"
            );
            if approval {
                let clock = Clock::default();
                let end = clock.now() + HANG;
                loop {
                    if !client.status(true).unwrap().questions.is_empty() {
                        break;
                    }
                    assert!(clock.now() < end, "approval was not published");
                    thread::yield_now();
                }
            }
            cfg.profile.model = "next-idle-only".into();
            client.configure(&cfg).unwrap();
            let one = prompt(&client, "queued one\nfull text", None).unwrap();
            let two = prompt(&client, "queued two", None).unwrap();
            assert!(one.queued && two.queued);
            assert!(!client.send_now(first.run + 1).unwrap());
            // Accepted follow-up work must not reload the mutable config or use
            // the queueing view's next launch instead of the original one.
            fs::write(config_path, b"invalid configuration").unwrap();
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
            assert_eq!(cancelled.run, first.run);
            assert_eq!(cancelled.error.as_deref(), Some("Cancelled"));
            assert!(cancelled.recorded);
            assert!(
                !client.send_now(first.run).unwrap(),
                "stale force-send cannot retarget"
            );
            assert_eq!(
                client.stop(first.run).unwrap(),
                lh_host::client::Stop::Ended,
                "stale stop cannot retarget"
            );
            release.send(()).unwrap();
            let clock = Clock::default();
            let end = clock.now() + HANG;
            loop {
                let update = client.status(true).unwrap();
                if update.busy.is_none() {
                    // The status names the last run that ended: the
                    // follow-up, not the cancelled one before it.
                    let finished = update.failure.as_ref().expect("the follow-up ended");
                    assert_eq!(finished.run, next);
                    assert_eq!(finished.outcome, Some(Outcome::Completed));
                    assert!(finished.recorded);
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
    fn an_answer_settles_its_question_once_across_views() {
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
        lh_testkit::write(
            &config_path,
            lh_testkit::config(
                json!({"endpoint":format!("{}/chat/completions",peer.url),"model":"synthetic"}),
            ),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let view = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        let other = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        let receipt = prompt(&view, "initial", Some(0)).unwrap();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        let question = loop {
            let update = view.status(true).unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                break question;
            }
            assert!(clock.now() < end, "question was not published");
            thread::yield_now();
        };
        // The first answer settles the question; nothing answers it twice.
        assert!(
            view.answer(receipt.run, question.id, Approval::Deny)
                .unwrap()
        );
        assert!(
            !other
                .answer(receipt.run, question.id, Approval::Deny)
                .unwrap(),
            "the question is already answered"
        );
        drop(view);
        drop(other);
        let clock = Clock::default();
        let end = clock.now() + HANG;
        while socket_path(tmp.path()).unwrap().exists() {
            assert!(clock.now() < end, "answered authority did not exit");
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
        lh_testkit::write(
            &config_path,
            lh_testkit::config(
                json!({"endpoint":format!("{}/chat/completions",peer.url),"model":"synthetic"}),
            ),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let first = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        let receipt = prompt(&first, "initial", Some(0)).unwrap();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        let question = loop {
            let update = first.status(true).unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                break question;
            }
            assert!(clock.now() < end, "question was not published");
            thread::yield_now();
        };
        let mut second = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        assert_eq!(first.incarnation, second.incarnation);
        assert_eq!(second.current_run(), Some(receipt.run));
        let old_launch = first.launch().clone();
        cfg.variables = Arc::new(lh_host::executor::Variables::new(vec![(
            "NEXT_IDLE_ONLY".into(),
            "changed".into(),
        )]));
        second.configure(&cfg).unwrap();
        assert_ne!(second.launch().variables, old_launch.variables);
        let queued = prompt(&second, "queued\nfull multiline input", None).unwrap();
        assert!(queued.queued);
        assert_eq!(queued.run, receipt.run);
        assert_ne!(queued.client, receipt.client);
        drop(first);
        assert_eq!(
            second.status(true).unwrap().questions.len(),
            1,
            "disconnect must retain runtime's reply sender"
        );
        assert!(
            !second
                .answer(receipt.run + 1, question.id, Approval::AllowOnce)
                .unwrap()
        );
        assert_eq!(
            second.stop(receipt.run + 1).unwrap(),
            lh_host::client::Stop::Ended
        );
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
            let update = second.status(true).unwrap();
            if let Some(finished) = (update.failure.as_ref()).filter(|end| end.run == receipt.run) {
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
        lh_testkit::write(
            &config_path,
            lh_testkit::config(json!({
                "endpoint": format!("{}/chat/completions", peer.url), "model": "synthetic",
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let first = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        let second = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        let observed_idle = second.current_run();
        assert_eq!(observed_idle, None);
        let incarnation = second.incarnation.clone();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        let (mut seen, mut old_run) = (Some(0), None);
        for index in 0..2 {
            let accepted = aimed(
                &first,
                &format!("initial-{index}"),
                seen,
                &incarnation,
                None,
            )
            .unwrap();
            let asked = loop {
                let update = first.status(true).unwrap();
                if let Some(asked) = update.questions.into_iter().next() {
                    assert_eq!(asked.run, accepted.run);
                    assert_eq!(asked.tool_call_id, format!("asked-{index}"));
                    break asked;
                }
                assert_eq!(
                    update.busy,
                    Some(accepted.run),
                    "target run ended before asking: {:?}",
                    update.failure
                );
                assert!(clock.now() < end, "target run did not ask");
                thread::yield_now();
            };
            second.status(true).unwrap(); // refreshes the Client cache, not the caller's target
            assert_eq!(second.current_run(), Some(accepted.run));
            assert_eq!(
                aimed(
                    &second,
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
                aimed(&second, "delayed idle", seen, &incarnation, observed_idle)
                    .unwrap_err()
                    .name(),
                "RuntimeChanged"
            );
            if let Some(old) = old_run {
                assert_ne!(old, accepted.run);
                assert_eq!(
                    aimed(&second, "delayed old run", None, &incarnation, Some(old))
                        .unwrap_err()
                        .name(),
                    "RuntimeChanged"
                );
            }
            let queued = aimed(
                &second,
                &format!("queued-{index}"),
                None,
                &incarnation,
                Some(accepted.run),
            )
            .unwrap();
            assert!(queued.queued);
            assert_eq!(queued.run, accepted.run);
            assert_eq!(second.status(true).unwrap().queued, [queued]);
            assert!(first.answer(asked.run, asked.id, Approval::Deny).unwrap());
            let finished = loop {
                let update = second.status(true).unwrap();
                if update.busy.is_none() {
                    break update;
                }
                assert!(clock.now() < end, "target run did not finish");
                thread::yield_now();
            };
            assert!(finished.queued.is_empty());
            assert_eq!(
                aimed(
                    &second,
                    "finished target",
                    None,
                    &incarnation,
                    Some(accepted.run)
                )
                .unwrap_err()
                .name(),
                "RuntimeChanged"
            );
            seen = finished.seen;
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
        let users: Vec<_> = lh_testkit::records(&path.join("conversation.jsonl"))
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
        lh_testkit::write(
            &config_path,
            lh_testkit::config(json!({
                "endpoint":format!("{}/chat/completions",peer.url), "model":"synthetic",
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let watcher = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        let script = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        let previous = prompt(&watcher, "previous run", Some(0)).unwrap();
        let clock = Clock::default();
        let end = clock.now() + HANG;
        let before = loop {
            let update = watcher.status(true).unwrap();
            if update.busy.is_none() {
                assert_eq!(update.ended.unwrap().run, previous.run);
                break update.seen;
            }
            assert!(clock.now() < end, "previous run did not finish");
            thread::yield_now();
        };
        let admission = scripted(
            &script,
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
            scripted(
                &script,
                crate::turn::Task::Prompt("must not queue".into()),
                None,
                Some("refused name"),
            )
            .unwrap_err()
            .name(),
            "SessionBusy"
        );
        assert_eq!(
            prompt(&watcher, "stale idle input", before)
                .unwrap_err()
                .name(),
            "RuntimeChanged"
        );
        let observed = watcher.status(true).unwrap();
        assert_eq!(observed.busy, Some(admission.receipt.run));
        assert!(
            observed.queued.is_empty(),
            "refusals must not enqueue input"
        );
        let initial = script.status(true).unwrap();
        assert!(
            initial.ended.is_none()
                && initial
                    .failure
                    .is_none_or(|end| end.run != previous.run + 1),
            "old completions must be fenced out"
        );
        release.send(()).unwrap();
        let (own, own_end) = loop {
            let update = script.status(true).unwrap();
            assert!(update.questions.is_empty());
            assert!(update.returned.is_empty());
            if let Some(ended) = update.ended {
                break (ended, update.seen);
            }
            assert!(clock.now() < end, "scripted root did not finish");
            thread::yield_now();
        };
        assert_eq!(own.run, admission.receipt.run);
        assert_eq!(own.outcome, Some(Outcome::ApprovalRequired));
        assert!(own.recorded);
        assert!(own.done.is_none(), "durable Done comes only from the log");
        let mut tail =
            lh_host::session::follow::Tail::scripted(&path, admission.log_end.unwrap_or(0));
        let durable = tail.read_through(own_end.unwrap()).unwrap().unwrap();
        assert_eq!(tail.bytes(), own_end.unwrap());
        assert!(durable.records.iter().any(|(_, record)| {
            matches!(record, lh_core::record::Record::Message { message } if message.content.as_deref() == Some("scripted root"))
        }));
        assert!(!durable.records.iter().any(|(_, record)| {
            matches!(record, lh_core::record::Record::Message { message } if message.content.as_deref() == Some("previous run"))
        }));
        let history = lh_host::session::history(&path, &lh_host::cancel::Flag::new(false)).unwrap();
        assert_eq!(
            history.settings.unwrap().name.as_deref(),
            Some("admitted name")
        );
        let cancelled = scripted(
            &script,
            crate::turn::Task::Prompt("cancelled scripted root".into()),
            own_end,
            None,
        )
        .unwrap();
        assert_eq!(arrival.recv_timeout(HANG).unwrap(), 2);
        assert_eq!(
            watcher.status(true).unwrap().busy,
            Some(cancelled.receipt.run)
        );
        assert_eq!(
            watcher.stop(cancelled.receipt.run).unwrap(),
            lh_host::client::Stop::Stopped
        );
        release.send(()).unwrap();
        loop {
            let update = script.status(true).unwrap();
            if let Some(finished) = (update.ended.as_ref()).filter(|end| end.run != own.run) {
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
            lh_testkit::write(
                &config_path,
                lh_testkit::config(json!({
                    "endpoint": format!("{}/chat/completions", peer.url), "model": "synthetic",
                })),
            );
            let mut cfg = Config::load(&config_path, None).unwrap();
            cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
            let sessions = tmp.path().join("sessions");
            file::create_dir(&sessions).unwrap();
            let path = sessions.join("one");
            let root = tmp.path().to_owned();
            let (ready, receive) = mpsc::sync_channel(1);
            let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
            receive.recv_timeout(HANG).unwrap();
            let first = Client::open(
                &cfg,
                &path,
                &sessions,
                None,
                Clock::test(None),
                crate::runtime::START,
            )
            .unwrap();
            // A held writer refuses before header, prompt, or Done writes.
            let (writer, _) = lh_host::session::Session::open(&path).unwrap();
            let text = "receive only\nwhole recovered text\n";
            let receipt = prompt(&first, text, Some(0)).unwrap();
            let clock = Clock::default();
            let end = clock.now() + HANG;
            let offered = loop {
                let update = first.status(true).unwrap();
                if update.busy.is_none() {
                    break update;
                }
                assert!(clock.now() < end, "refused turn did not finish");
                thread::yield_now();
            };
            let refused = offered.ended.as_ref().expect("the refused run ended");
            assert_eq!(refused.run, receipt.run);
            assert!(!refused.recorded);
            assert_eq!(refused.error.as_deref(), Some("SessionBusy"));
            assert_eq!(offered.returned.len(), 1);
            assert_eq!(offered.returned[0].receipt, receipt);
            assert_eq!(offered.returned[0].text, text);
            assert!(
                fs::read(path.join("conversation.jsonl"))
                    .unwrap()
                    .is_empty()
            );
            assert!(
                first.status(true).unwrap().returned.is_empty(),
                "offers are locally deduplicated"
            );
            assert_eq!(
                first
                    .acknowledge(offered.returned[0].sequence + 1)
                    .unwrap_err()
                    .name(),
                "RuntimeCursor"
            );
            drop(writer);
            let second = Client::open(
                &cfg,
                &path,
                &sessions,
                None,
                Clock::test(None),
                crate::runtime::START,
            )
            .unwrap();
            // The unacknowledged holder must not block independent work that
            // fits alongside its still-reserved full recovery text.
            scripted(
                &second,
                crate::turn::Task::Prompt("independent".into()),
                Some(0),
                None,
            )
            .unwrap();
            loop {
                let update = second.status(true).unwrap();
                assert!(
                    update.returned.is_empty(),
                    "attached origin retains recovery rights"
                );
                if update.busy.is_none() {
                    let ended = update.ended.expect("its own run ended");
                    assert!(ended.recorded);
                    assert_eq!(ended.outcome, Some(Outcome::Completed));
                    break;
                }
                assert!(clock.now() < end, "independent work did not finish");
                thread::yield_now();
            }
            drop(first); // no delivery acknowledgment, despite two receives
            assert!(second.status(false).unwrap().returned.is_empty());
            let receiver = Client::open(
                &cfg,
                &path,
                &sessions,
                None,
                Clock::test(None),
                crate::runtime::START,
            )
            .unwrap();
            let recovered = loop {
                assert!(
                    second.status(true).unwrap().returned.is_empty(),
                    "scripted polling must leave orphaned input to ordinary views"
                );
                let update = receiver.status(true).unwrap();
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
            let accepted = if targeted {
                aimed(
                    &receiver,
                    "after actual delivery",
                    recovered.seen,
                    &receiver.incarnation,
                    None,
                )
            } else {
                prompt(&receiver, "after actual delivery", recovered.seen)
            }
            .unwrap(); // no intervening acknowledgment poll
            assert!(!accepted.queued);
            loop {
                let update = receiver.status(true).unwrap();
                assert!(update.returned.is_empty());
                if update.busy.is_none() {
                    let ended = update.ended.expect("its own run ended");
                    assert!(ended.recorded);
                    assert_eq!(ended.outcome, Some(Outcome::Completed));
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
            let users: Vec<_> = lh_testkit::records(&path.join("conversation.jsonl"))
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
        lh_testkit::write(
            &config_path,
            lh_testkit::config(json!({
                "endpoint": "http://127.0.0.1:1/chat/completions", "model": "synthetic",
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let sessions = tmp.path().join("sessions");
        let path = sessions.join("one");
        let clients: Vec<_> = (0..CLIENTS)
            .map(|_| {
                Client::open(
                    &cfg,
                    &path,
                    &sessions,
                    None,
                    Clock::test(None),
                    crate::runtime::START,
                )
                .unwrap()
            })
            .collect();
        // No greeting or executable identity has been sent by this peer.
        let mut stream = lh_host::socket::connect(
            &socket(tmp.path(), &identity()).unwrap(),
            lh_host::client::WAIT,
        )
        .unwrap();
        let refusal: serde_json::Value = read(&mut stream, WAIT).unwrap();
        assert_eq!(
            refusal,
            json!({"status":"refused", "value":"RuntimeClientLimit"})
        );
        assert!(incoming(&mut stream, Some(WAIT)).unwrap().is_none());
        // The real client must preserve the static refusal, not retry discovery
        // until it turns into RuntimeStartup or attempt an autostart.
        let error = Client::open(
            &cfg,
            &sessions.join("excess"),
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .err()
        .unwrap();
        assert_eq!(error.name(), "RuntimeClientLimit");
        assert!(error.facts().is_empty());
        assert!(!retry_startup(&error));
        assert!(
            clients
                .first()
                .unwrap()
                .status(true)
                .unwrap()
                .busy
                .is_none()
        );
        assert!(clients.last().unwrap().status(true).unwrap().busy.is_none());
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
            views: Mutex::new(BTreeMap::new()),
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
    #[test]
    fn a_watch_waits_on_its_own_connection_while_commands_are_served() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let config_path = tmp.path().join("config.json");
        lh_testkit::write(
            &config_path,
            lh_testkit::config(
                json!({"endpoint":format!("{}/chat/completions",peer.url),"model":"synthetic"}),
            ),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(lh_host::executor::Variables::new(Vec::new()));
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let client = Client::open(
            &cfg,
            &path,
            &sessions,
            None,
            Clock::test(None),
            crate::runtime::START,
        )
        .unwrap();
        let (version, status) = client.watch(0, true).unwrap();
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
        let end = clock.now() + HANG;
        let ended = loop {
            if let Some(ended) = status.ended.filter(|_| status.busy.is_none()) {
                break ended;
            }
            assert!(clock.now() < end, "the run did not end");
            (since, status) = client.watch(since, true).unwrap();
        };
        assert_eq!(ended.run, receipt.run);
        assert_eq!(ended.outcome, Some(Outcome::Completed));
        drop(client);
        while socket_path(tmp.path()).unwrap().exists() {
            assert!(clock.now() < end, "watched authority did not exit");
            thread::yield_now();
        }
        join.join().unwrap().unwrap();
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn a_wake_answers_every_watch_of_the_session_and_a_closed_view_ends_its_watch() {
        let tmp = tempdir();
        let sessions = tmp.path().join("sessions");
        file::create_dir(&sessions).unwrap();
        let path = sessions.join("one");
        let root = tmp.path().to_owned();
        let (ready, receive) = mpsc::sync_channel(1);
        let join = thread::spawn(move || serve(&root, Some(ready), Clock::test(None)));
        receive.recv_timeout(HANG).unwrap();
        let start = || connect(tmp.path(), &Clock::test(None), crate::runtime::START).unwrap();
        let mut commands = start();
        let Reply::Opened { view, .. } = commands
            .call(Action::Open {
                path: path.as_os_str().as_bytes().into(),
                sessions: sessions.as_os_str().as_bytes().into(),
                name: None,
            })
            .unwrap()
        else {
            panic!("not opened");
        };
        let mut watch = start();
        assert!(matches!(
            watch.call(Action::Join { view }).unwrap(),
            Reply::Joined
        ));
        let mut other = start();
        assert!(matches!(
            other
                .call(Action::Open {
                    path: path.as_os_str().as_bytes().into(),
                    sessions: sessions.as_os_str().as_bytes().into(),
                    name: None,
                })
                .unwrap(),
            Reply::Opened { .. }
        ));
        let watching = |watch: &mut lh_host::client::Connection, since| {
            watch.call(Action::Watch {
                since,
                returned: 0,
                warnings: 0,
                claim: true,
            })
        };
        let Reply::Changed { version, .. } = watching(&mut watch, 0).unwrap() else {
            panic!("no status");
        };
        // Another view's wake answers the waiting watch with a newer version.
        let (watch, answered) = thread::scope(|scope| {
            let waiting = scope.spawn(move || {
                let reply = watching(&mut watch, version);
                (watch, reply)
            });
            let wake = other.call(Action::Wake).unwrap();
            assert!(matches!(wake, Reply::Accepted(true)));
            waiting.join().unwrap()
        });
        let mut watch = watch;
        let Reply::Changed { version: woken, .. } = answered.unwrap() else {
            panic!("no status");
        };
        assert!(woken > version);
        // A wake with no watch waiting answers the next one.
        assert!(matches!(
            commands.call(Action::Wake).unwrap(),
            Reply::Accepted(true)
        ));
        let Reply::Changed { version, .. } = watching(&mut watch, woken).unwrap() else {
            panic!("no status");
        };
        assert!(version > woken);
        // A view whose command connection closes ends the watch it left; the
        // watch names the newest version, so it waits rather than answers.
        let ended = thread::scope(|scope| {
            let waiting = scope.spawn(|| watching(&mut watch, version));
            drop(commands);
            waiting.join().unwrap()
        });
        assert_eq!(ended.err().unwrap().name(), "RuntimeView");
        drop(watch);
        drop(other);
        join.join().unwrap().unwrap();
    }
}
