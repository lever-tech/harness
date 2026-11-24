//! One connection, plain or TLS. Every read and write obeys the idle timeout,
//! optional absolute deadline, and cancel flag, including rustls' internal I/O.
//! Between requests a connection is parked without them, and resumed under
//! the next request's.
use crate::{
    cancel::{self, Flag},
    clock::Clock,
};
use lh_core::error::{Error, Fact, Result};
use rustls::{ClientConfig, ClientConnection, StreamOwned, pki_types::ServerName};
use std::{
    io::{self, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    os::fd::AsRawFd,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(20);
/// The longest one open waits, lookup, connect and TLS handshake included,
/// whatever the idle timeout: an unreachable or stalling peer fails in
/// seconds, not minutes.
pub(super) const CONNECT: Duration = Duration::from_secs(15);
/// Lookup and connect threads alive at once. A lookup cannot be cancelled,
/// so a thread outlives a request that gave up on it; past this many, a
/// connect is refused instead of adding another.
const CONNECTS: usize = 16;
static CONNECTING: AtomicUsize = AtomicUsize::new(0);
/// The seconds a connection with nothing unanswered is silent before the
/// system asks the peer whether it is still there, the seconds between two
/// asks, and how many go unanswered before the connection is ended. A path
/// that died without a word while a reply was on its way fails a read in
/// half a minute, and the request is sent again: the idle timeout alone
/// waits its whole length, and cannot tell such a path from a model that
/// thinks. A silent connection that is asked is also one no address
/// translator on the way forgets.
const PROBE: [libc::c_int; 3] = [15, 5, 3];
#[cfg(target_os = "macos")]
const PROBE_AFTER: libc::c_int = libc::TCP_KEEPALIVE;
#[cfg(not(target_os = "macos"))]
const PROBE_AFTER: libc::c_int = libc::TCP_KEEPIDLE;
/// A send the peer leaves unacknowledged ends the connection in half a
/// minute, which the asks above do not cover: a pooled connection whose
/// route changed fails its request instead of waiting the idle timeout.
#[cfg(target_os = "macos")]
const UNACKED: (libc::c_int, libc::c_int) = (0x80, 30); // TCP_RXT_CONNDROPTIME, seconds
#[cfg(not(target_os = "macos"))]
const UNACKED: (libc::c_int, libc::c_int) = (libc::TCP_USER_TIMEOUT, 30_000);

/// Has the system ask the peer of `socket`, as `PROBE` says.
fn probe(socket: &TcpStream) -> io::Result<()> {
    let [after, every, times] = PROBE;
    let options = [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, PROBE_AFTER, after),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, every),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, times),
        (libc::IPPROTO_TCP, UNACKED.0, UNACKED.1),
    ];

    for (level, name, value) in options {
        let size = size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: a live socket, and one initialized int of the size said.
        let status = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                name,
                (&raw const value).cast(),
                size,
            )
        };

        if status != 0 {
            return Err(io::Error::last_os_error());
        }
    }

    Ok(())
}

/// One connect thread counted while it lives.
struct Counted(&'static AtomicUsize);
impl Counted {
    fn take(count: &'static AtomicUsize) -> Result<Self> {
        count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < CONNECTS).then_some(n + 1)
            })
            .map(|_| Self(count))
            .map_err(|_| Error::new("ConnectLimit"))
    }
}
impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Milliseconds of machine sleep after which what was open across it is
/// taken as cut: the peer, or a router on the way, may have dropped the
/// connection without a word, and waiting finds out only at a timeout.
const SLEPT_MS: u64 = 10_000;

#[derive(Clone, Copy)]
struct Limits<'a> {
    flags: (&'a Flag, Option<&'a Flag>),
    clock: &'a Clock,
    deadline: Option<Instant>,
    /// The clock's `slept_ms` when the request began.
    slept: u64,
}
impl<'a> Limits<'a> {
    fn new(
        flags: (&'a Flag, Option<&'a Flag>),
        clock: &'a Clock,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            flags,
            clock,
            deadline,
            slept: clock.slept_ms(),
        }
    }
    fn check(self) -> Result<()> {
        cancel::check(self.flags.0)?;
        if let Some(flag) = self.flags.1 {
            cancel::check(flag)?;
        }
        if self.deadline.is_some_and(|end| self.clock.now() >= end) {
            return Err(Error::new("RequestTimeout"));
        }
        if self.clock.slept_ms() > self.slept + SLEPT_MS {
            let why = Fact::Detail("why", "connection lost during sleep".into());
            let slept = Fact::Detail("slept ms", self.clock.slept_ms().to_string());
            return Err(Error::new("Suspended").with(why).with(slept));
        }
        Ok(())
    }
    fn wait(self, maximum: Duration) -> Result<Duration> {
        cancel::check(self.flags.0)?;
        if let Some(flag) = self.flags.1 {
            cancel::check(flag)?;
        }
        let remaining = self.deadline.map_or(maximum, |end| {
            end.saturating_duration_since(self.clock.now())
        });
        if remaining.is_zero() {
            return Err(Error::new("RequestTimeout"));
        }
        Ok(maximum.min(remaining))
    }
}

/// rustls may perform several successful socket operations within one
/// complete_io/read/write call. The socket itself must enforce the deadline.
struct Socket<'a> {
    socket: TcpStream,
    limits: Limits<'a>,
}
impl Read for Socket<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let tick = self.limits.wait(TICK)?;
        if self.limits.deadline.is_some() {
            self.socket.set_read_timeout(Some(tick))?;
        }
        let result = self.socket.read(buf);
        // Data after a sleep: the path lived through it.
        if matches!(result, Ok(1..)) {
            self.limits.slept = self.limits.clock.slept_ms();
        }
        self.limits.check()?;
        result
    }
}
impl Write for Socket<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let tick = self.limits.wait(TICK)?;
        if self.limits.deadline.is_some() {
            self.socket.set_write_timeout(Some(tick))?;
        }
        let result = self.socket.write(buf);
        self.limits.check()?;
        result
    }
    fn flush(&mut self) -> io::Result<()> {
        self.limits.check()?;
        let result = self.socket.flush();
        self.limits.check()?;
        result
    }
}

enum Inner<'a> {
    Plain(Socket<'a>),
    Tls(Box<StreamOwned<ClientConnection, Socket<'a>>>),
    /// Handed back to the pool: nothing more is read or written here.
    Parked,
}
/// A connection between requests: its socket and TLS state, without any
/// request's flag, clock or deadline.
pub(super) struct Idle {
    socket: TcpStream,
    tls: Option<Box<ClientConnection>>,
    /// The clock's `slept_ms` when it was parked.
    slept: u64,
}
impl Idle {
    /// Whether the peer may still take a request: nothing to read, not even
    /// the end, and no sleep since, whose lost end no read can see. A server
    /// that closed it, or said anything unasked, already left; checking
    /// costs no byte of the next request.
    pub(super) fn open(&self, clock: &Clock) -> bool {
        if clock.slept_ms() > self.slept + SLEPT_MS {
            return false;
        }
        let mut byte = [0];
        let peeked = (self.socket.set_nonblocking(true)).and_then(|()| self.socket.peek(&mut byte));
        let blocked = matches!(peeked, Err(ref e) if e.kind() == ErrorKind::WouldBlock);
        blocked && self.socket.set_nonblocking(false).is_ok()
    }
}
#[cfg(test)]
impl Idle {
    /// Waits, bounded, for the peer's end of stream.
    pub(super) fn wait_closed(&self) -> bool {
        let mut byte = [0];
        self.socket
            .set_read_timeout(Some(lh_testkit::HANG))
            .unwrap();
        let ended = matches!(self.socket.peek(&mut byte), Ok(0));
        self.socket.set_read_timeout(Some(TICK)).unwrap();
        ended
    }
}
pub(super) struct Stream<'a> {
    inner: Inner<'a>,
    /// The longest one read or write waits.
    pub(super) idle: Duration,
    limits: Limits<'a>,
}

/// Runs one blocking connect or lookup step on a bounded helper thread, so
/// neither a slow lookup nor a silent peer holds up cancellation. A thread
/// left behind drops its result once the OS call returns.
fn bounded<T: Send + 'static>(
    name: &str,
    limits: Limits<'_>,
    end: Instant,
    step: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    limits.check()?;
    let (sender, receiver) = mpsc::sync_channel(1);
    let counted = Counted::take(&CONNECTING)?;
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _counted = counted;
            let _ = sender.send(step());
        })
        .map_err(|_| Error::new("TransportSetup"))?;
    loop {
        limits.check()?;
        let remaining = end.saturating_duration_since(limits.clock.now());
        if remaining.is_zero() {
            return Err(Error::new("RequestTimeout"));
        }
        match receiver.recv_timeout(TICK.min(remaining)) {
            Ok(result) => {
                limits.check()?;
                if limits.clock.now() >= end {
                    return Err(Error::new("RequestTimeout"));
                }
                return result;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(Error::new("TransportFailed")),
        }
    }
}

/// Resolves `host:port` on a bounded helper thread, within `end`.
pub(super) fn resolve(
    host: &str,
    port: u16,
    flags: (&Flag, Option<&Flag>),
    clock: &Clock,
    end: Instant,
    deadline: Option<Instant>,
) -> Result<Vec<SocketAddr>> {
    let limits = Limits::new(flags, clock, deadline);
    let address = (host.to_owned(), port);
    bounded("lookup", limits, end, move || {
        (address.0.as_str(), address.1)
            .to_socket_addrs()
            .map(Iterator::collect)
            .map_err(|error| {
                let mut failed = Error::new("LookupFailed");
                if let Some(code) = error.raw_os_error() {
                    failed = failed.with(lh_core::error::Fact::Os(code));
                }
                failed
            })
    })
}

impl<'a> Stream<'a> {
    /// Connects one resolved `address` on a helper thread, within `end`.
    pub(super) fn connect_address(
        address: SocketAddr,
        flags: (&'a Flag, Option<&'a Flag>),
        idle: Duration,
        clock: &'a Clock,
        end: Instant,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let limits = Limits::new(flags, clock, deadline);
        let timer = clock.clone();
        let socket = bounded("connect", limits, end, move || {
            let left = end.saturating_duration_since(timer.now());
            if left.is_zero() {
                return Err(Error::new("RequestTimeout"));
            }
            match TcpStream::connect_timeout(&address, left) {
                Ok(socket) => {
                    if timer.now() >= end {
                        return Err(Error::new("RequestTimeout"));
                    }
                    Ok(socket)
                }
                Err(error) => {
                    let cause = error.raw_os_error();
                    if matches!(cause, Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM)) {
                        return Err(Error::new("ResourceExhausted")
                            .with(lh_core::error::Fact::Os(cause.unwrap())));
                    }
                    let failed = Error::new("ConnectFailed");
                    Err(match cause {
                        Some(code) => failed.with(lh_core::error::Fact::Os(code)),
                        None => failed,
                    })
                }
            }
        })?;
        let failed = |_| Error::new("TransportFailed");
        socket.set_nodelay(true).map_err(failed)?;
        probe(&socket).map_err(failed)?;
        let tick = limits.wait(TICK)?;
        socket.set_read_timeout(Some(tick)).map_err(failed)?;
        socket.set_write_timeout(Some(tick)).map_err(failed)?;
        Ok(Self {
            inner: Inner::Plain(Socket { socket, limits }),
            idle,
            limits,
        })
    }

    #[cfg(test)]
    pub(super) fn connect(
        host: &str,
        port: u16,
        flags: (&'a Flag, Option<&'a Flag>),
        idle: Duration,
        clock: &'a Clock,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let bound = clock.now() + CONNECT;
        let end = deadline.map_or(bound, |end| end.min(bound));
        let addresses = resolve(host, port, flags, clock, end, deadline)?;
        let mut last = None;
        for (index, address) in addresses.iter().enumerate() {
            let left = end.saturating_duration_since(clock.now());
            if left.is_zero() {
                return Err(Error::new("RequestTimeout"));
            }
            let share = (left / (addresses.len() - index) as u32).max(Duration::from_nanos(1));
            match Self::connect_address(*address, flags, idle, clock, clock.now() + share, deadline)
            {
                Ok(stream) => return Ok(stream),
                Err(error)
                    if matches!(
                        error.name(),
                        Error::CANCELLED | "ResourceExhausted" | "ConnectLimit" | "TransportSetup"
                    ) =>
                {
                    return Err(error);
                }
                Err(error) => last = Some(error),
            }
        }
        Err(last.unwrap_or_else(|| Error::new("ConnectFailed")))
    }

    /// Replaces this stream's absolute deadline and restores socket ticks.
    pub(super) fn set_deadline(&mut self, deadline: Option<Instant>) -> Result<()> {
        self.limits.deadline = deadline;
        let tick = self.limits.wait(TICK)?;
        let failed = |_| Error::new("TransportFailed");
        match &mut self.inner {
            Inner::Plain(s) => {
                s.limits.deadline = deadline;
                s.socket.set_read_timeout(Some(tick)).map_err(failed)?;
                s.socket.set_write_timeout(Some(tick)).map_err(failed)?;
            }
            Inner::Tls(tls) => {
                tls.sock.limits.deadline = deadline;
                tls.sock
                    .socket
                    .set_read_timeout(Some(tick))
                    .map_err(failed)?;
                tls.sock
                    .socket
                    .set_write_timeout(Some(tick))
                    .map_err(failed)?;
            }
            Inner::Parked => return Err(Error::new("TransportFailed")),
        }
        Ok(())
    }
    /// A parked connection, under this request's flag, clock and deadline.
    pub(super) fn resume(
        idle: Idle,
        flags: (&'a Flag, Option<&'a Flag>),
        timeout: Duration,
        clock: &'a Clock,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let limits = Limits::new(flags, clock, deadline);
        limits.check()?;
        let tick = limits.wait(TICK)?;
        let failed = |_| Error::new("TransportFailed");
        idle.socket.set_read_timeout(Some(tick)).map_err(failed)?;
        idle.socket.set_write_timeout(Some(tick)).map_err(failed)?;
        let socket = Socket {
            socket: idle.socket,
            limits,
        };
        let inner = match idle.tls {
            Some(conn) => Inner::Tls(Box::new(StreamOwned::new(*conn, socket))),
            None => Inner::Plain(socket),
        };
        Ok(Self {
            inner,
            idle: timeout,
            limits,
        })
    }
    /// The connection without this request's limits, leaving nothing here;
    /// `None` when it cannot carry another request.
    pub(super) fn park(&mut self) -> Option<Idle> {
        let slept = self.limits.clock.slept_ms();
        match std::mem::replace(&mut self.inner, Inner::Parked) {
            Inner::Plain(socket) => Some(Idle {
                socket: socket.socket,
                tls: None,
                slept,
            }),
            Inner::Tls(tls) => {
                let StreamOwned { mut conn, sock } = *tls;
                // Records already taken in may hold bytes nobody asked for,
                // or the server's goodbye.
                let state = conn.process_new_packets().ok()?;
                let quiet = state.plaintext_bytes_to_read() == 0 && !state.peer_has_closed();
                quiet.then(|| Idle {
                    socket: sock.socket,
                    tls: Some(Box::new(conn)),
                    slept,
                })
            }
            Inner::Parked => None,
        }
    }
    pub(super) fn check(&self) -> Result<()> {
        self.limits.check()
    }
    /// TLS over this connection, checked against `host`, once the handshake
    /// is done: a peer that fails it never sees a request byte.
    pub(super) fn tls(self, config: &Arc<ClientConfig>, host: &str) -> Result<Self> {
        self.check()?;
        let Inner::Plain(socket) = self.inner else {
            return Err(Error::new("TransportFailed"));
        };
        let name =
            ServerName::try_from(host.to_owned()).map_err(|_| Error::new("InvalidEndpoint"))?;
        let connection = ClientConnection::new(config.clone(), name)
            .map_err(|_| Error::new("TransportSetup"))?;
        let mut stream = Self {
            inner: Inner::Tls(Box::new(StreamOwned::new(connection, socket))),
            ..self
        };
        let limits = stream.limits;
        // A tick that runs out mid-handshake resumes where it stopped.
        stream.retry(|inner| match inner {
            Inner::Tls(tls) => {
                while tls.conn.is_handshaking() {
                    limits.check()?;
                    tls.conn.complete_io(&mut tls.sock)?;
                    limits.check()?;
                }
                Ok(())
            }
            Inner::Plain(_) | Inner::Parked => Ok(()),
        })?;
        Ok(stream)
    }
    /// Runs `step` until it stops waiting, each wait bounded by the idle
    /// timeout. Successful operations also check the absolute bound, so a
    /// continuous trickle never resets the request's total lifetime.
    fn retry<T>(&mut self, mut step: impl FnMut(&mut Inner<'a>) -> io::Result<T>) -> io::Result<T> {
        let start = self.limits.clock.now();
        loop {
            let result = step(&mut self.inner);
            // What the socket read since a sleep forgave it.
            match &self.inner {
                Inner::Plain(socket) => self.limits.slept = socket.limits.slept,
                Inner::Tls(tls) => self.limits.slept = tls.sock.limits.slept,
                Inner::Parked => {}
            }
            self.check()?;
            match result {
                Ok(value) => return Ok(value),
                // A tick ran out. The system's own word that the peer is
                // gone is `TimedOut`, and a failure like any other.
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    if self.limits.clock.since(start) >= self.idle {
                        return Err(Error::new("RequestTimeout").into());
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(failure(&e).into()),
            }
        }
    }
}
impl Read for Stream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.retry(|inner| match inner {
            Inner::Plain(s) => s.read(buf),
            Inner::Tls(s) => s.read(buf),
            Inner::Parked => Err(Error::new("TransportFailed").into()),
        })
    }
}
impl Write for Stream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.retry(|inner| match inner {
            Inner::Plain(s) => s.write(buf),
            Inner::Tls(s) => s.write(buf),
            Inner::Parked => Err(Error::new("TransportFailed").into()),
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        self.retry(|inner| match inner {
            Inner::Plain(s) => s.flush(),
            Inner::Tls(s) => s.flush(),
            Inner::Parked => Err(Error::new("TransportFailed").into()),
        })
    }
}

/// A certificate the roots do not vouch for, or that names another host,
/// is not a dropped connection: trying again gets the same certificate.
fn failure(error: &io::Error) -> Error {
    if let Some(error) = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<Error>())
    {
        return error.clone();
    }
    let tls = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>());
    match tls {
        Some(rustls::Error::InvalidCertificate(_)) => Error::new("UntrustedCertificate"),
        _ => Error::new("TransportFailed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair<'a>(
        clock: &'a Clock,
        flags: (&'a Flag, Option<&'a Flag>),
        deadline: Option<Instant>,
    ) -> (Stream<'a>, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(TICK)).unwrap();
        socket.set_write_timeout(Some(TICK)).unwrap();
        peer.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        peer.set_write_timeout(Some(lh_testkit::HANG)).unwrap();
        let limits = Limits::new(flags, clock, deadline);
        (
            Stream {
                inner: Inner::Plain(Socket { socket, limits }),
                idle: Duration::from_millis(100),
                limits,
            },
            peer,
        )
    }

    #[test]
    fn a_connection_has_the_system_ask_a_silent_peer() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let idle = Duration::from_secs(1);

        let stream = Stream::connect("127.0.0.1", port, (&flag, None), idle, &clock, None);
        let Inner::Plain(plain) = stream.unwrap().inner else {
            panic!("a new connection is plain");
        };

        let set = |level, name| {
            let mut value: libc::c_int = 0;
            let mut size = size_of::<libc::c_int>() as libc::socklen_t;
            let fd = plain.socket.as_raw_fd();
            // SAFETY: a live socket, and room for the one int asked for.
            let status =
                unsafe { libc::getsockopt(fd, level, name, (&raw mut value).cast(), &mut size) };
            assert_eq!(status, 0);

            value
        };

        assert_ne!(set(libc::SOL_SOCKET, libc::SO_KEEPALIVE), 0);
        assert_eq!(set(libc::IPPROTO_TCP, PROBE_AFTER), PROBE[0]);
        assert_eq!(set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL), PROBE[1]);
        assert_eq!(set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT), PROBE[2]);
        assert_eq!(set(libc::IPPROTO_TCP, UNACKED.0), UNACKED.1);
    }

    #[test]
    fn a_sleep_cuts_only_a_stream_silent_after_it() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let (mut stream, mut peer) = pair(&clock, (&flag, None), None);
        let mut byte = [0];

        // Data after each wake: short sleeps do not add up.
        for ms in [20_000, SLEPT_MS, SLEPT_MS] {
            clock.suspend(Duration::from_millis(ms));
            peer.write_all(b"r").unwrap();
            stream.read_exact(&mut byte).unwrap();
        }
        clock.suspend(Duration::from_millis(SLEPT_MS + 1));
        let error = Error::from(stream.read(&mut byte).unwrap_err());
        assert_eq!(error.name(), "Suspended");
        assert!(
            error
                .facts()
                .contains(&Fact::Detail("slept ms", "50001".into()))
        );

        // A sleep cuts past the limit, not at it.
        let limits = Limits::new((&flag, None), &clock, None);
        clock.suspend(Duration::from_millis(SLEPT_MS));
        assert!(limits.check().is_ok());
        clock.suspend(Duration::from_millis(1));
        assert_eq!(limits.check().unwrap_err().name(), "Suspended");
    }

    #[test]
    fn connect_threads_past_the_cap_are_refused_until_one_ends() {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let mut taken: Vec<_> = (0..CONNECTS)
            .map(|_| Counted::take(&COUNT).unwrap())
            .collect();
        assert_eq!(Counted::take(&COUNT).err().unwrap().name(), "ConnectLimit");
        taken.pop();
        taken.push(Counted::take(&COUNT).unwrap());
        drop(taken);
        assert_eq!(COUNT.load(Ordering::Acquire), 0);
    }

    #[test]
    fn successful_repeated_io_does_not_extend_the_absolute_deadline() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let (mut stream, mut peer) = pair(
            &clock,
            (&flag, None),
            Some(clock.now() + Duration::from_secs(30)),
        );
        let mut byte = [0];
        for _ in 0..3 {
            stream.write_all(b"w").unwrap();
            peer.read_exact(&mut byte).unwrap();
            peer.write_all(b"r").unwrap();
            stream.read_exact(&mut byte).unwrap();
            clock.advance(Duration::from_secs(10));
        }
        for error in [
            stream.write(b"w").unwrap_err(),
            stream.read(&mut byte).unwrap_err(),
            stream.flush().unwrap_err(),
        ] {
            assert_eq!(Error::from(error).name(), "RequestTimeout");
        }
    }

    #[test]
    fn successful_step_crossing_the_deadline_is_not_accepted() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let (mut stream, _peer) = pair(
            &clock,
            (&flag, None),
            Some(clock.now() + Duration::from_secs(30)),
        );
        let error = stream
            .retry(|_| {
                clock.advance(Duration::from_secs(30));
                Ok(1)
            })
            .unwrap_err();
        assert_eq!(Error::from(error).name(), "RequestTimeout");
    }

    #[test]
    fn no_deadline_preserves_idle_only_successful_io() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let (mut stream, mut peer) = pair(&clock, (&flag, None), None);
        let mut byte = [0];
        for _ in 0..3 {
            clock.advance(Duration::from_secs(60));
            stream.write_all(b"w").unwrap();
            peer.read_exact(&mut byte).unwrap();
            peer.write_all(b"r").unwrap();
            stream.read_exact(&mut byte).unwrap();
            stream.flush().unwrap();
        }
        let deadline = Some(clock.now() + Duration::from_millis(5));
        let limits = Limits::new((&flag, None), &clock, deadline);
        assert_eq!(limits.wait(TICK).unwrap(), Duration::from_millis(5));
        clock.advance(Duration::from_millis(5));
        assert_eq!(limits.wait(TICK).unwrap_err().name(), "RequestTimeout");
    }

    #[test]
    fn idle_timeout_fires_at_the_limit_and_not_before() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let (mut stream, _peer) = pair(&clock, (&flag, None), None);
        let idle = stream.idle;
        let just_under = idle - Duration::from_millis(1);

        // One tick short of `idle` keeps waiting until data arrives.
        let mut waited = false;
        let ok = stream
            .retry(|_| {
                if !waited {
                    waited = true;
                    clock.advance(just_under);
                    return Err(io::Error::from(ErrorKind::WouldBlock));
                }
                Ok(1)
            })
            .unwrap();
        assert_eq!(ok, 1);

        // Reaching `idle` on a stalled wait ends the read with RequestTimeout.
        let error = stream
            .retry(|_| {
                clock.advance(idle);
                Err::<usize, _>(io::Error::from(ErrorKind::WouldBlock))
            })
            .unwrap_err();
        assert_eq!(Error::from(error).name(), "RequestTimeout");
    }
}
