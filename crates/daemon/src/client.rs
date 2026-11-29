//! Two blocking socket halves. Only the reader runs on a background thread.
//!
//! The owner is on this machine, behind its socket, or anywhere a command
//! reaches: `through` runs one and talks to its stdin and stdout, which
//! `lh pipe` at the other end joins to the owner's socket there.
//!
//! Disable the default `server` feature to omit registry, actors and workers.
use crate::transport::{LINE_LIMIT, RECORD_LIMIT, encode, read_line, read_line_checked};
use lh_core::error::{Error, Fact, Result};
use lh_host::{
    cancel, file,
    socket::{self, reader::Reader},
};
use lh_session::protocol::{Down, Greeting, Up, VERSION, valid_client};
use std::{
    io::{BufReader, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::UnixStream,
            process::CommandExt,
        },
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod start;

/// Whether this error is a way to the owner that went away: the owner is
/// still there, or will be again, and a client may come back to it. A path
/// that is wrong is not this, and waiting for it mends nothing.
pub fn lost(error: &Error) -> bool {
    let place = |fact: &Fact| matches!(fact, Fact::Path(_));
    if error.name() == Error::FILE_NOT_FOUND && error.facts().iter().any(place) {
        return false;
    }

    start::unavailable(error) || start::hung_up(error) || error.name() == "HostUnreachable"
}

/// Maximum time spent connecting, greeting or writing one request.
pub const WAIT: Duration = Duration::from_secs(3);
/// How long a command may take to reach an owner elsewhere and be greeted.
const FAR_WAIT: Duration = Duration::from_secs(30);
/// Why an owner elsewhere answered as another version.
const FAR_OTHER: &str = "the lh the command reaches is of another version than this one: \
    have the same lh at both ends";
/// Why an owner of another version answered at all.
const OTHER: &str = "the sessions here are owned by an lh of another version that is in use: \
    close its other clients and let its turns end, or end it, then come again";
/// Buffered messages before the reader waits for the consumer to catch up.
pub const QUEUE: usize = 64;

/// One attachment. A slow consumer backpressures the reader, never loses messages.
/// Dropping it closes the socket and receiver before joining; sessions keep running.
pub struct Connection {
    writer: UnixStream,
    wake: OwnedFd,
    reader: Option<JoinHandle<()>>,
    /// Every complete message, in order. Closure means disconnected or invalid input.
    pub events: Receiver<Down>,
    client: String,
    /// The configuration file path the owner advertised in `Down::Hello`, when known.
    config: Option<String>,
    /// The command the connection goes through, when the owner is elsewhere.
    through: Option<Child>,
}

/// A prompt identity nobody has had: sixteen hex digits, not all zero.
fn identity() -> Result<String> {
    let mut bytes = [0; 8];
    file::fill(&mut bytes)?;
    bytes[0] |= 1;

    Ok(lh_core::digest::hex(&bytes))
}

/// Opens an attachment with a fresh prompt identity and checks the protocol version.
pub fn open(path: &Path, attended: bool) -> Result<Connection> {
    open_as(path, &identity()?, attended)
}

/// Connects to an owner wherever `command` reaches one: `/bin/sh` runs the
/// line, and its stdin and stdout are the connection, as `ssh HOST lh pipe`
/// makes them. Nothing is started here and no state of this machine is
/// read. What the command writes to stderr is the person's to read, and it
/// may ask them at the terminal, as `ssh` does for a passphrase.
pub fn through(command: &str, attended: bool, client: Option<String>) -> Result<Connection> {
    let client = match client {
        Some(client) => client,
        None => identity()?,
    };
    let (near, far) = lh_host::executor::pair()?;

    let mut shell = Command::new("/bin/sh");
    shell.arg("-c").arg(command);
    shell.stdin(Stdio::from(OwnedFd::from(far.try_clone()?)));
    shell.stdout(Stdio::from(OwnedFd::from(far)));

    if caught(libc::SIGINT) {
        // Ctrl-C reaches the command as it reaches this client, which
        // catches it to stop a turn: the request to stop has to pass
        // through the command. An exec makes a caught signal the default
        // again, so the command is told to ignore it, and is ended by this
        // client when it leaves.
        // SAFETY: signal is async-signal-safe; nothing else runs after fork.
        unsafe {
            shell.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_IGN);
                Ok(())
            });
        }
    }

    let mut child = lh_host::executor::spawn(&mut shell)?;
    // Its far end is the command's alone now: when the command ends, so
    // does the wait for an answer.
    drop(shell);

    match greet(near, &client, attended, "", FAR_WAIT) {
        Ok(mut connection) => {
            connection.through = Some(child);

            Ok(connection)
        }

        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();

            Err(match error.name() {
                "ProtocolVersion" => {
                    Error::new("ProtocolVersion").with(Fact::Reason(FAR_OTHER.into()))
                }
                // The command said why on stderr, if it knew.
                "DaemonClosed" => Error::new("HostUnreachable"),
                _ => error,
            }
            .with(Fact::Detail("through", command.into())))
        }
    }
}

/// Whether this process handles `signal` itself, neither left as it was nor
/// ignored.
fn caught(signal: libc::c_int) -> bool {
    // SAFETY: sigaction is plain C storage, and only read here.
    let action = unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut action);

        action.sa_sigaction
    };

    action != libc::SIG_DFL && action != libc::SIG_IGN
}

/// Connects directly to the owner socket in `state_dir` without a second
/// greeting handshake, for callers that already verified the running daemon.
pub fn open_socket(state_dir: &Path) -> Result<UnixStream> {
    let path = state_dir.canonicalize()?.join("daemon.sock");
    let stream = socket::connect(&path, WAIT)?;
    socket::peer(&stream)?;

    Ok(stream)
}

/// Which lh the file at `program` is, for `Up::Hello`: another file, or
/// this one written anew, is another.
pub fn build(program: &Path) -> Result<String> {
    let file = std::fs::metadata(program)?;
    let (changed, nanos) = (file.mtime(), file.mtime_nsec());

    Ok(format!(
        "{:x}.{:x}.{:x}.{changed:x}.{nanos:x}",
        file.dev(),
        file.ino(),
        file.size()
    ))
}

/// Reuses a logical prompt identity, for reconciling previously submitted keys.
pub fn open_as(path: &Path, client: &str, attended: bool) -> Result<Connection> {
    attach(path, client, attended, "", WAIT)
}

fn attach(
    path: &Path,
    client: &str,
    attended: bool,
    build: &str,
    wait: Duration,
) -> Result<Connection> {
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
    let writer = socket::connect(path, wait)?;
    socket::peer(&writer)?;

    greet(writer, client, attended, build, remaining()?)
}

/// Greets the owner at the other end of `writer` within `wait`, and reads
/// what it sends from then on.
fn greet(
    mut writer: UnixStream,
    client: &str,
    attended: bool,
    build: &str,
    wait: Duration,
) -> Result<Connection> {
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
    if !valid_client(client) {
        return Err(Error::new("InvalidClient"));
    }
    writer.set_write_timeout(Some(remaining()?))?;
    // Its reads are ended by a `shutdown` of `writer`, from the thread that
    // owns the connection.
    let mut input = BufReader::new(Reader::new(writer.try_clone()?));
    let hello = encode(
        &Up::Hello {
            attended,
            version: VERSION,
            client: client.into(),
            build: build.into(),
        },
        RECORD_LIMIT,
    )?;
    if let Err(error) = writer.write_all(&hello) {
        // An owner at capacity may have sent a refusal frame and closed
        // before our hello was written.
        if let Some(refused) = read_refusal(&mut input, remaining) {
            return Err(refused);
        }
        return Err(closed(error.into()));
    }
    let greeting = read_line_checked(&mut input, 8192, |reader| {
        let stream = reader.get_ref().stream();
        stream.set_read_timeout(Some(remaining()?))?;

        // An answer, or the signal of a client that is asked to leave
        // while it waits for one: a command may take its time to reach an
        // owner elsewhere.
        let mut waited = [
            libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: cancel::CANCELLED.wake_fd()?,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ms = remaining()?.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: two initialized pollfds; both descriptors outlive the call.
        unsafe { libc::poll(waited.as_mut_ptr(), 2, ms) };

        cancel::check(&cancel::CANCELLED)
    })
    .map_err(closed)?
    .ok_or(Error::new("DaemonClosed"))?;

    // An owner with no room for this client says so in place of a greeting.
    if let Some(refused) = refusal(&greeting) {
        return Err(refused);
    }
    match Greeting::read(&greeting) {
        Some(owner) if owner.version == VERSION => {}
        Some(_) => return Err(Error::new("ProtocolVersion").with(Fact::Reason(OTHER.into()))),
        None => return Err(Error::new("DaemonProtocol")),
    }
    let config = match serde_json::from_slice::<Down>(&greeting) {
        Ok(Down::Hello { config, .. }) => config,
        _ => return Err(Error::new("DaemonProtocol")),
    };
    // Only the greeting has a read deadline. Partial frames remain in this
    // single blocking reader until newline or disconnection.
    writer.set_read_timeout(None)?;
    writer.set_write_timeout(Some(WAIT))?;
    let (wake, mut wake_writer) = pipe()?;
    let (delivery, events) = mpsc::sync_channel(QUEUE);
    let reader = thread::Builder::new()
        .name("daemon-client-read".into())
        .spawn(move || {
            while let Ok(Some(line)) = read_line(&mut input, LINE_LIMIT) {
                let Ok(down) = serde_json::from_slice::<Down>(&line) else {
                    break;
                };
                if delivery.send(down).is_err() || notify(&mut wake_writer).is_err() {
                    break;
                }
            }
            let _ = input.get_ref().stream().shutdown(Shutdown::Both);
            // Close the channel before the pipe: EOF wakes the UI even on failure.
            drop(delivery);
            drop(wake_writer);
        })?;
    Ok(Connection {
        writer,
        wake,
        reader: Some(reader),
        events,
        client: client.into(),
        config,
        through: None,
    })
}

/// What the owner answered instead of a greeting, when it had no room for
/// this client: its own words, as they came.
fn refusal(greeting: &[u8]) -> Option<Error> {
    let Down::Failed { error, .. } = serde_json::from_slice::<Down>(greeting).ok()? else {
        return None;
    };

    Some(Error::new("DaemonRefused").with(Fact::Told(error.display_detail().to_owned())))
}

/// Reads a refusal frame that arrived before `Hello` could be written.
fn read_refusal(
    input: &mut BufReader<Reader>,
    remaining: impl Fn() -> Result<Duration>,
) -> Option<Error> {
    let wait = remaining().ok()?;
    let _ = input.get_ref().stream().set_read_timeout(Some(wait));
    let line = read_line(input, 1024).ok()??;
    refusal(&line)
}

/// The far side went before it answered: a command that ends with our hello
/// unread gives a reset or a broken pipe, where a quiet end gives an end of
/// file. Each is the same close, without an answer.
fn closed(error: Error) -> Error {
    let named = |fact: &Fact| matches!(fact, Fact::Os(code) if [libc::EPIPE, libc::ECONNRESET].contains(code));

    if error.facts().iter().any(named) {
        Error::new("DaemonClosed")
    } else {
        error
    }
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

    /// Readable when messages arrive; a full pipe coalesces wake bytes.
    /// Drain the nonblocking pipe and then the channel, not one message per byte.
    /// EOF means closure; this connection owns the descriptor.
    pub fn wake_fd(&self) -> BorrowedFd<'_> {
        self.wake.as_fd()
    }

    /// The prompt identity sent in Hello. Keys must only grow within this identity.
    pub fn identity(&self) -> &str {
        &self.client
    }

    /// The configuration file path the owner advertised in `Down::Hello`, when known.
    pub fn config(&self) -> Option<&str> {
        self.config.as_deref()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.writer.shutdown(Shutdown::Both);

        // Release a reader waiting in send before joining it. Keep the wake
        // read end alive until then so its final notification is safe too.
        let (_, empty) = mpsc::channel();
        drop(std::mem::replace(&mut self.events, empty));

        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }

        // The command has nothing left to carry. The sessions are the
        // owner's, wherever it is, and go on.
        if let Some(mut command) = self.through.take() {
            let _ = command.kill();
            let _ = command.wait();
        }
    }
}

fn notify(writer: &mut impl Write) -> std::io::Result<()> {
    match writer.write_all(&[1]) {
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        result => result,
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

/// A detached launch, with an injectable executable, config and readiness bound.
pub struct Launch {
    pub program: std::path::PathBuf,
    pub config: Option<std::path::PathBuf>,
    pub wait: Duration,
    /// Whether a person is at this connection.
    pub attended: bool,
    /// The name to connect under, for a client that comes back as the one
    /// it was. Without it a new one is made up.
    pub client: Option<String>,
    /// Which lh `program` is, for `Up::Hello`: an owner that is another and
    /// that nobody uses makes way for this one. Empty keeps whatever owner
    /// there is.
    pub build: String,
}

impl Launch {
    /// Uses this executable, the default config and a three-second readiness bound.
    pub fn current() -> Result<Self> {
        let program = std::env::current_exe()?;

        Ok(Self {
            build: build(&program)?,
            program,
            config: None,
            wait: WAIT,
            attended: false,
            client: None,
        })
    }
}

/// Connects to the owner, starting one when there is none, with explicit
/// process configuration for embedders and tests.
pub fn connect_or_start_with(state_dir: &Path, launch: &Launch) -> Result<Connection> {
    start::connect(state_dir, launch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_wake_pipe_is_already_a_notification() {
        let (_read, mut write) = pipe().unwrap();
        let bytes = [1];
        loop {
            match write.write(&bytes) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("{error}"),
            }
        }
        notify(&mut write).unwrap();
    }
}
