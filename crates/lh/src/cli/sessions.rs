//! The owner's list, printed once or followed without taking a terminal.
use super::{Invocation, config_path, resolve};
use lh_core::error::{Error, Result};
use lh_daemon::client::{self, Connection, Launch};
use lh_front::width::columns;
use lh_host::{
    cancel::{self, Signals},
    clock::Clock,
    config, output,
};
use lh_session::{
    protocol::Down,
    roster::{self, Brief},
};
use std::{
    collections::BTreeMap,
    io::{self, Write},
    os::fd::AsRawFd,
    path::PathBuf,
    sync::{atomic::Ordering, mpsc::RecvTimeoutError},
    time::Duration,
};

/// How often a quiet watch checks for interruption or a closed output pipe.
const LOOK: Duration = Duration::from_millis(100);

pub(super) fn run(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let _signals = Signals::install()?;
    let result = list(invocation, out);

    match result {
        Err(error) if error.name() == "BrokenPipe" && output::Stdout::closed() => Ok(0),
        _ if cancel::CANCELLED.load(Ordering::Acquire) => Ok(130),
        result => result,
    }
}

/// Keeps one current brief per id; updates never accumulate a history.
fn list(invocation: &Invocation<'_>, out: &mut dyn Write) -> Result<u8> {
    let state = invocation
        .get("state-dir")
        .map(PathBuf::from)
        .map_or_else(config::state_root, Ok)?;
    let mut launch = Launch::current()?;
    if invocation.has("config") {
        launch.config = Some(config_path(invocation)?);
    }

    let mut connection = client::connect_or_start_with(&state, &launch)?;
    let mut briefs: BTreeMap<_, _> = resolve::watch(&mut connection)?
        .into_iter()
        .map(|brief| (brief.id.clone(), brief))
        .collect();
    let clock = Clock::from_env();
    let json = invocation.has("json");
    print(out, &briefs, None, json, clock.wall_ms())?;

    if !invocation.has("watch") {
        return Ok(0);
    }

    loop {
        if stdout_closed()? {
            return Ok(0);
        }
        cancel::check(&cancel::CANCELLED)?;

        match connection.events.recv_timeout(LOOK) {
            Ok(Down::Briefs { briefs: changed }) => {
                drain(&connection);
                for brief in changed {
                    let id = brief.id.clone();
                    briefs.insert(id.clone(), brief);
                    print(out, &briefs, Some(&id), json, clock.wall_ms())?;
                }
            }
            Ok(_) => drain(&connection),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(Error::new("DaemonClosed")),
        }
    }
}

/// Prints shared rows, padding by display columns rather than UTF-8 bytes.
fn print(
    out: &mut dyn Write,
    briefs: &BTreeMap<String, Brief>,
    changed: Option<&str>,
    json: bool,
    now: u64,
) -> Result<()> {
    if json {
        if let Some(id) = changed {
            output::json(out, &briefs[id])?;
        } else {
            for (_, brief) in roster::list(briefs.values(), None) {
                output::json(out, brief)?;
            }
        }
        return Ok(());
    }

    let mut rows = lh_view::roster::rows(briefs, None, now);
    if let Some(id) = changed
        && !rows.iter().any(|row| row.id == id)
    {
        // A quiet child is omitted from the initial list, but its updates
        // still have rows. Looking from its root includes it without "here".
        let root = id.split('/').next();
        rows.extend(
            lh_view::roster::rows(briefs, root, now)
                .into_iter()
                .filter(|row| row.id == id),
        );
    }

    let name = rows
        .iter()
        .map(|row| columns(&row.name))
        .max()
        .unwrap_or(0)
        .min(32);
    let about = rows
        .iter()
        .map(|row| columns(&row.about))
        .max()
        .unwrap_or(0);
    for row in rows {
        if changed.is_some_and(|id| id != row.id) {
            continue;
        }
        let name_pad = " ".repeat(name.saturating_sub(columns(&row.name)));
        let about_pad = " ".repeat(about.saturating_sub(columns(&row.about)));
        writeln!(
            out,
            "{}{name_pad}  {}{about_pad}  {}",
            row.name, row.about, row.aside
        )?;
    }
    out.flush()?;
    Ok(())
}

/// Releases wake bytes as well as channel messages on a long-lived watch.
fn drain(connection: &Connection) {
    let mut bytes = [0u8; 256];
    // SAFETY: the connection owns this nonblocking descriptor and writable storage.
    unsafe {
        libc::read(
            connection.wake_fd().as_raw_fd(),
            bytes.as_mut_ptr().cast(),
            bytes.len(),
        );
    }
}

/// Notices a closed reader even when no session has changed to cause a write.
fn stdout_closed() -> Result<bool> {
    let mut fd = libc::pollfd {
        fd: libc::STDOUT_FILENO,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one initialized poll descriptor, checked without waiting.
    let result = unsafe { libc::poll(&mut fd, 1, 0) };
    if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
        return Err(io::Error::last_os_error().into());
    }
    if fd.revents & (libc::POLLERR | libc::POLLHUP) != 0 {
        return Ok(true);
    }

    // macOS reports a named FIFO as writable even after its reader leaves.
    // Probe only a writable descriptor: zero bytes add no output or backpressure.
    if fd.revents & libc::POLLOUT != 0 {
        // SAFETY: stdout is borrowed, and the empty slice is valid for a zero-byte write.
        let written = unsafe { libc::write(fd.fd, b"".as_ptr().cast(), 0) };
        if written < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EPIPE) {
            return Ok(true);
        }
    }

    Ok(false)
}
