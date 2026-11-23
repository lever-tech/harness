//! The persistent owner. Terminal attachments never own this lifetime.
use super::{Invocation, config_path};
use lh_core::error::{Error, Result};
use lh_daemon::{
    journal::Journal,
    registry::{Post, Registry, scan},
    sessions::{Host, LIVE_BUDGET},
    socket::Server,
};
use lh_host::{
    cancel::{self, Signals},
    clock::Clock,
    config, file,
};
use std::{
    io::Write,
    os::fd::AsRawFd,
    path::PathBuf,
    sync::{
        atomic::Ordering,
        mpsc::{Sender, channel},
    },
};

/// How long the owner stays with no client, in seconds, unless `--rest`
/// says: it asks to leave after one such time at the least and two at the
/// most. Nothing is lost by leaving: whoever comes next starts one.
const REST: f64 = 300.0;

/// Asks the registry to leave if no turn runs. True when it does.
fn rests(inbox: &Sender<Post>) -> bool {
    let (reply, answer) = channel();

    inbox.send(Post::Yield(reply.into())).is_ok() && answer.recv().unwrap_or(false)
}

/// Runs in the foreground; the launcher, not the owner, detaches it.
pub(super) fn run(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    let _signals = Signals::install()?;
    let state = invocation
        .get("state-dir")
        .map(PathBuf::from)
        .map_or_else(config::state_root, Ok)?;
    file::create_dir(&state)?;
    let rest = match invocation.get("rest") {
        Some(seconds) => seconds
            .parse()
            .ok()
            .filter(|seconds: &f64| (0.0..=86_400.0).contains(seconds))
            .ok_or_else(|| super::invalid("--rest", Some(invocation.spec)))?,
        None => REST,
    };
    // No time to wait is no leaving.
    let rest = match (rest * 1000.0) as libc::c_int {
        0 => -1,
        ms => ms,
    };
    let build = match invocation.get("build") {
        Some(build) => build.to_owned(),
        None => lh_daemon::client::build(&std::env::current_exe()?)?,
    };
    let clock = Clock::from_env();
    let mut log = None;
    let mut server = Server::bind_with(&state, build.clone(), |dir| {
        Journal::cap(dir);
        log = Some(lh_daemon::socket::open_log(dir));
        Journal::open(dir, clock.clone())
    })
    .map_err(|error| {
        if error.name() == "SocketInUse" {
            Error::new("DaemonAlreadyRunning").with(lh_core::error::Fact::Reason(
                "a daemon is already running for this state directory".into(),
            ))
        } else {
            error
        }
    })?;
    // The names this owner holds, watched so that one taken away or
    // replaced ends the owner instead of leaving it under another's name.
    let watch = server.watch()?;
    let log = log.expect("bind_with invokes callback")?;
    // SAFETY: only live owned descriptors; subsequent stdout/stderr, including
    // main's error path, go to this private append-only diagnostic file.
    unsafe {
        if libc::fcntl(log.as_raw_fd(), libc::F_SETFL, libc::O_APPEND) < 0
            || libc::dup2(log.as_raw_fd(), libc::STDOUT_FILENO) < 0
            || libc::dup2(log.as_raw_fd(), libc::STDERR_FILENO) < 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    let config = config_path(invocation)?;
    let sessions = state.join("sessions");
    file::create_dir(&sessions)?;
    let host = Host::new(&config, clock.clone());
    let (registry, mailbox) = Registry::new(sessions.clone(), host, LIVE_BUDGET);
    let inbox = registry.inbox();
    let net_inbox = inbox.clone();
    let mut network = lh_host::network::Watcher::start(move |event| {
        let _ = net_inbox.send(Post::Network(event));
    });
    if !network.state().is_online() {
        let _ = inbox.send(Post::Network(lh_host::network::NetworkEvent::Offline));
    }
    let scanned = scan::scan(&sessions, &inbox);
    for (id, error) in scanned.unreadable {
        writeln!(std::io::stderr(), "session {id}: {error}")?;
    }
    let registry = std::thread::Builder::new()
        .name("registry".into())
        .spawn(move || {
            registry.run(mailbox, || clock.moment());

            // It ends by itself when the owner makes way for another lh.
            cancel::CANCELLED.store(true, Ordering::SeqCst);
        })?;
    let stopped = cancel::CANCELLED.wake_fd()?;
    writeln!(std::io::stderr(), "daemon ready build={build}")?;
    let mut peers = Vec::new();
    let mut alone = false;
    let result = loop {
        if cancel::CANCELLED.load(Ordering::Acquire) {
            break Ok(());
        }
        let mut fds = [
            libc::pollfd {
                fd: server.fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stopped,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: watch.fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: every poll descriptor outlives this blocking call.
        let status = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, rest) };
        if status < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break Err(error.into());
        }
        if cancel::CANCELLED.load(Ordering::Acquire) {
            break Ok(());
        }
        // The socket or the directory above it was renamed, unlinked or
        // replaced: this owner's name no longer reaches it, and whatever
        // holds the name now is not this one's to remove.
        if fds[2].revents & libc::POLLIN != 0 && !watch.valid() {
            break Ok(());
        }
        peers.retain(|peer: &lh_daemon::socket::Peer| !peer.is_closed());

        // A rest went by with nobody here, and nobody was before it. Only
        // this loop lets a client in, so none comes while it asks.
        if status == 0 {
            if alone && peers.is_empty() && rests(&inbox) {
                break Ok(());
            }
            alone = peers.is_empty();
            continue;
        }

        if fds[0].revents & libc::POLLIN != 0 {
            alone = false;

            match server.accept(inbox.clone()) {
                Ok(peer) => peers.push(peer),
                Err(error)
                    if matches!(
                        error.name(),
                        "ConnectionCapacity" | "ConnectionRejected" | "InvalidPeer"
                    ) => {}

                // Nobody was there after all, or a signal came first.
                Err(error)
                    if [libc::EINTR, libc::EAGAIN].iter().any(|code| {
                        let os = lh_core::error::Fact::Os(*code);

                        error.facts().contains(&os)
                    }) => {}
                Err(error) => break Err(error),
            }
        }
    };
    // Keep the directory lock until every old actor has synced and joined;
    // otherwise a new owner could open logs that this one still owns.
    network.stop();
    server.stop_accepting();
    drop(peers);
    let _ = inbox.send(Post::Shutdown);
    // The registry stops each turn it holds and ends when the last one has
    // stopped: this join waits that long, and any bound on it belongs to the
    // registry's own shutdown, not to this thread.
    let joined = registry.join().map_err(|_| Error::new("RegistryPanicked"));
    drop(server);
    joined?;
    result?;
    Ok(0)
}
