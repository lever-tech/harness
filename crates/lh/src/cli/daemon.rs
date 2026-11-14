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
    config,
    file::{self, Directory, Open},
};
use std::{io::Write, os::fd::AsRawFd, path::PathBuf, sync::atomic::Ordering};

/// Runs in the foreground; the launcher, not the owner, detaches it.
pub(super) fn run(invocation: &Invocation<'_>, _out: &mut dyn Write) -> Result<u8> {
    let _signals = Signals::install()?;
    let state = invocation
        .get("state-dir")
        .map(PathBuf::from)
        .map_or_else(config::state_root, Ok)?;
    file::create_dir(&state)?;
    let build = match invocation.get("build") {
        Some(build) => build.to_owned(),
        None => lh_daemon::client::build(&std::env::current_exe()?)?,
    };
    let clock = Clock::from_env();
    let directory = Directory::open(&state)?;
    let journal = Journal::open(&directory, clock.clone());
    let mut server = Server::bind(&state, build, journal).map_err(|error| {
        if error.name() == "SocketInUse" {
            Error::new("DaemonAlreadyRunning").with(lh_core::error::Fact::Reason(
                "a daemon is already running for this state directory".into(),
            ))
        } else {
            error
        }
    })?;
    let log = directory.file("daemon.log", Open::Either)?;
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
    writeln!(std::io::stderr(), "daemon ready")?;
    let mut peers = Vec::new();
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
        ];
        // SAFETY: both poll descriptors outlive this blocking call.
        let status = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, -1) };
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
        peers.retain(|peer: &lh_daemon::socket::Peer| !peer.is_closed());
        if fds[0].revents & libc::POLLIN != 0 {
            match server.accept(inbox.clone()) {
                Ok(peer) => peers.push(peer),
                Err(error)
                    if matches!(
                        error.name(),
                        "ConnectionCapacity" | "ConnectionRejected" | "InvalidPeer"
                    ) => {}
                Err(error)
                    if error
                        .facts()
                        .contains(&lh_core::error::Fact::Os(libc::EINTR)) => {}
                Err(error) => break Err(error),
            }
        }
    };
    // Keep the directory lock until every old actor has synced and joined;
    // otherwise a new owner could open logs that this one still owns.
    server.stop_accepting();
    drop(peers);
    let _ = inbox.send(Post::Shutdown);
    let joined = registry.join().map_err(|_| Error::new("RegistryPanicked"));
    drop(server);
    joined?;
    result?;
    Ok(0)
}
