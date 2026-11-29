//! A bounded, kernel-notified start race. The listener lock chooses the owner.
use super::{Connection, Launch, attach};
use lh_core::error::{Error, Fact, Result};
use lh_host::{
    file::{self, Directory, Open},
    socket::{LockWatch, Watch},
};
use std::{
    io::{Seek, SeekFrom},
    os::{
        fd::AsRawFd,
        unix::{fs::MetadataExt, process::CommandExt},
    },
    path::Path,
    process::{Command, Stdio},
    time::Instant,
};

pub(super) fn connect(state: &Path, launch: &Launch) -> Result<Connection> {
    if launch.wait.is_zero() {
        return Err(Error::new("DaemonStartupTimeout"));
    }
    let until = Instant::now()
        .checked_add(launch.wait)
        .ok_or(Error::new("InvalidStartupWait"))?;
    file::create_dir(state)?;
    let directory = Directory::open(state)?;
    let state = directory.path().canonicalize()?;
    lh_host::socket::safe_ancestors(&state)?;
    let path = state.join("daemon.sock");
    let identity = match &launch.client {
        Some(client) => client.clone(),
        None => super::identity()?,
    };
    let attach = |wait| attach(&path, &identity, launch.attended, &launch.build, wait);
    let left = match attach(launch.wait) {
        Ok(connection) => return Ok(connection),
        Err(error) if unavailable(&error) => None,
        Err(error) if hung_up(&error) => Some(error),
        Err(error) => return Err(error),
    };
    // Serialize launchers on another stable directory inode, not a persistent
    // lock file. The daemon locks state itself; this gate covers only startup.
    let _starting = startup_lock(&state.join("sessions"), until)?;
    let left = match attach(until.saturating_duration_since(Instant::now())) {
        Ok(connection) => return Ok(connection),
        Err(error) if unavailable(&error) => left,
        Err(error) if hung_up(&error) => Some(error),
        Err(error) => return Err(error),
    };
    // An owner that went, or is going, still holds the state until its
    // sessions are closed: the one started here would find it taken and
    // leave at once. A refused or missing socket beside a held state is
    // that same owner a moment before its socket goes, so the wait is not
    // only for one that hung up. One that keeps the state never left: it
    // had no room.
    if let Err(error) = startup_lock(&state, until) {
        return Err(left.unwrap_or(error));
    }
    let mut log = directory.file(crate::socket::LOG, Open::Either)?;
    // Diagnostic output is append-only across competing launchers.
    // SAFETY: fcntl changes flags on a live file this function owns.
    if unsafe { libc::fcntl(log.as_raw_fd(), libc::F_SETFL, libc::O_APPEND) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    log.seek(SeekFrom::End(0))?;
    let mut command = Command::new(&launch.program);
    command.args(["daemon", "--state-dir"]).arg(&state);
    if let Some(config) = &launch.config {
        command.arg("--config").arg(config);
    }
    // The owner is called what this client calls it, whatever file runs:
    // one that came to another name would leave for the client it serves.
    if !launch.build.is_empty() {
        command.arg("--build").arg(&launch.build);
    }
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe; no allocation or locks after fork.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = lh_host::executor::spawn(&mut command)?;
    std::thread::Builder::new()
        .name("daemon-reap".into())
        .spawn(move || {
            let _ = child.wait();
        })?;
    loop {
        // Register before looking: creation between the snapshot and poll is
        // either a queued notification or an invalidated watch, never a lost wake.
        let watch = Watch::paths(&[path.clone(), state.join(crate::socket::LOG)])?;
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::new("DaemonStartupTimeout"));
        }
        match attach(remaining) {
            Ok(connection) => return Ok(connection),
            Err(error) if unavailable(&error) || error.name() == "UnsafePermissions" => {}
            Err(error) => return Err(error),
        }
        if !watch.valid() {
            continue;
        }
        let mut fd = libc::pollfd {
            fd: watch.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let remaining = until.saturating_duration_since(Instant::now());
        let ms = remaining.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: one initialized pollfd; the watch owns its descriptor.
        let status = unsafe { libc::poll(&mut fd, 1, ms) };
        if status < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return Err(std::io::Error::last_os_error().into());
        }
    }
}

pub(super) fn unavailable(error: &Error) -> bool {
    error.name() == Error::FILE_NOT_FOUND
        || os(error, &[libc::ENOENT, libc::ECONNREFUSED, libc::EAGAIN])
}

/// Whether the owner closed the connection without an answer.
pub(super) fn hung_up(error: &Error) -> bool {
    error.name() == "DaemonClosed" || os(error, &[libc::EPIPE, libc::ECONNRESET])
}

fn os(error: &Error, codes: &[i32]) -> bool {
    let named = |fact: &Fact| matches!(fact, Fact::Os(code) if codes.contains(code));

    error.facts().iter().any(named)
}

// Waits on an unlock notification, then competes for the exclusive launch gate.
fn startup_lock(path: &Path, until: Instant) -> Result<file::Locked> {
    file::create_dir(path)?;
    let _directory = Directory::open(path)?;
    let mut held = std::fs::File::open(path)?;
    let meta = held.metadata()?;
    loop {
        let watch = LockWatch::new(path, (meta.dev(), meta.ino()))?;
        match file::Locked::take(held)? {
            Ok(lock) => return Ok(lock),
            Err(file) => held = file,
        }

        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(Error::new("DaemonStartupTimeout"));
        }
        let mut fd = libc::pollfd {
            fd: watch.fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd and a live kernel unlock watch.
        if unsafe { libc::poll(&mut fd, 1, remaining.as_millis().min(i32::MAX as u128) as _) } < 0
            && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
        {
            return Err(std::io::Error::last_os_error().into());
        }
    }
}
