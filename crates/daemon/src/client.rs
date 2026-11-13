//! Two blocking socket halves. Only the reader runs on a background thread.
//!
//! Disable the default `server` feature to omit registry, actors and workers.
use crate::transport::{LINE_LIMIT, RECORD_LIMIT, encode, read_line, read_line_checked};
use lh_core::error::{Error, Result};
use lh_host::{file, socket};
use lh_session::protocol::{Down, Up, VERSION};
use std::{
    io::{BufReader, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::Path,
    sync::mpsc::{self, Receiver},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod start;

/// Maximum time spent connecting, greeting or writing one request.
pub const WAIT: Duration = Duration::from_secs(3);
/// A lagging consumer is disconnected, never allowed to stall the owner.
pub const QUEUE: usize = 4;

/// One attachment. Dropping it detaches; it does not stop any session.
pub struct Connection {
    writer: UnixStream,
    wake: OwnedFd,
    reader: Option<JoinHandle<()>>,
    /// Every complete message, in order. Closure means disconnected or invalid input.
    pub events: Receiver<Down>,
    client: String,
}

/// Opens an attachment with a fresh prompt identity and checks the protocol version.
pub fn open(path: &Path) -> Result<Connection> {
    let mut bytes = [0; 8];
    loop {
        file::fill(&mut bytes)?;
        if bytes != [0; 8] {
            break;
        }
    }
    open_as(path, &lh_core::digest::hex(&bytes))
}

/// Reuses a logical prompt identity, for reconciling previously submitted keys.
pub fn open_as(path: &Path, client: &str) -> Result<Connection> {
    attach(path, client, WAIT)
}

fn attach(path: &Path, client: &str, wait: Duration) -> Result<Connection> {
    let until = Instant::now()
        .checked_add(wait)
        .ok_or(Error::new("InvalidStartupWait"))?;
    let remaining = || {
        let wait = until.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            Err(Error::new("DaemonStartupTimeout"))
        } else {
            Ok(wait)
        }
    };
    let meta = socket::owned(path)?;
    if meta.permissions().mode() & 0o7777 != 0o600 {
        return Err(Error::new("UnsafePermissions"));
    }
    if client.len() != 16
        || client == "0000000000000000"
        || !client
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::new("InvalidClient"));
    }
    let mut writer = socket::connect(path, wait)?;
    socket::peer(&writer)?;
    writer.set_write_timeout(Some(remaining()?))?;
    let mut input = BufReader::new(writer.try_clone()?);
    writer.write_all(&encode(
        &Up::Hello {
            version: VERSION,
            client: client.into(),
        },
        RECORD_LIMIT,
    )?)?;
    let greeting = read_line_checked(&mut input, 1024, |reader| {
        reader.get_ref().set_read_timeout(Some(remaining()?))?;
        Ok(())
    })?
    .ok_or(Error::new("DaemonClosed"))?;
    match serde_json::from_slice::<Down>(&greeting)? {
        Down::Hello { version: VERSION } => {}
        Down::Hello { .. } => return Err(Error::new("ProtocolVersion")),
        _ => return Err(Error::new("DaemonProtocol")),
    }
    // Only the greeting has a read deadline. Partial frames remain in this
    // single blocking reader until newline or disconnection.
    writer.set_read_timeout(None)?;
    writer.set_write_timeout(Some(WAIT))?;
    let (wake, mut notify) = pipe()?;
    let (delivery, events) = mpsc::sync_channel(QUEUE);
    let reader = thread::Builder::new()
        .name("daemon-client-read".into())
        .spawn(move || {
            while let Ok(Some(line)) = read_line(&mut input, LINE_LIMIT) {
                let Ok(down) = serde_json::from_slice::<Down>(&line) else {
                    break;
                };
                if delivery.try_send(down).is_err() || notify.write_all(&[1]).is_err() {
                    break;
                }
            }
            let _ = input.get_ref().shutdown(Shutdown::Both);
            // Close the channel before the pipe: EOF wakes the UI even on failure.
            drop(delivery);
            drop(notify);
        })?;
    Ok(Connection {
        writer,
        wake,
        reader: Some(reader),
        events,
        client: client.into(),
    })
}

impl Connection {
    /// Writes exactly one bounded request with a socket write deadline.
    pub fn send(&mut self, up: &Up) -> Result<()> {
        let line = encode(up, RECORD_LIMIT)?;
        if let Err(error) = self.writer.write_all(&line) {
            let _ = self.writer.shutdown(Shutdown::Both);
            return Err(error.into());
        }
        Ok(())
    }

    /// One byte per message; drain bytes along with messages. EOF means closure.
    /// The descriptor is nonblocking and remains owned by this connection.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.wake.as_fd()
    }

    /// The prompt identity sent in Hello. Keys must only grow within this identity.
    pub fn identity(&self) -> &str {
        &self.client
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.writer.shutdown(Shutdown::Both);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn pipe() -> Result<(OwnedFd, std::fs::File)> {
    let mut fds = [0; 2];
    // SAFETY: pipe initializes two descriptors on success, owned immediately below.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: each fresh descriptor gets exactly one owner.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&read, &write] {
        // SAFETY: both descriptors are live; flags affect only these owned ends.
        if unsafe {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) < 0
                || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) < 0
        } {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok((read, write.into()))
}

/// Starts the current lh executable when the state directory has no daemon.
pub fn connect_or_start(state_dir: &Path) -> Result<Connection> {
    connect_or_start_with(state_dir, &Launch::current()?)
}

/// A detached launch, with an injectable executable, config and readiness bound.
pub struct Launch {
    pub program: std::path::PathBuf,
    pub config: Option<std::path::PathBuf>,
    pub wait: Duration,
}

impl Launch {
    /// Uses this executable, the default config and a three-second readiness bound.
    pub fn current() -> Result<Self> {
        Ok(Self {
            program: std::env::current_exe()?,
            config: None,
            wait: WAIT,
        })
    }
}

/// Like connect_or_start, with explicit process configuration for embedders/tests.
pub fn connect_or_start_with(state_dir: &Path, launch: &Launch) -> Result<Connection> {
    start::connect(state_dir, launch)
}
