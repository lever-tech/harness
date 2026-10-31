//! One connection, plain or TLS. Every read and write obeys the idle timeout,
//! optional absolute deadline, and cancel flag, including rustls' internal I/O.
use crate::{
    cancel::{self, Flag},
    clock::Clock,
    error::{Error, Result},
};
use rustls::{ClientConfig, ClientConnection, StreamOwned, pki_types::ServerName};
use std::{
    io::{self, ErrorKind, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

const TICK: Duration = Duration::from_millis(20);

#[derive(Clone, Copy)]
struct Limits<'a> {
    flag: &'a Flag,
    clock: &'a Clock,
    deadline: Option<Instant>,
}
impl Limits<'_> {
    fn check(self) -> Result<()> {
        cancel::check(self.flag)?;
        if self.deadline.is_some_and(|end| self.clock.now() >= end) {
            return Err(Error::new("RequestTimeout"));
        }
        Ok(())
    }
    fn wait(self, maximum: Duration) -> Result<Duration> {
        cancel::check(self.flag)?;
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
}
pub(super) struct Stream<'a> {
    inner: Inner<'a>,
    idle: Duration,
    limits: Limits<'a>,
}

impl<'a> Stream<'a> {
    /// Resolves and connects on a helper thread, so neither a slow lookup nor
    /// a silent peer holds up cancellation. A thread left behind drops its
    /// socket once its lookup returns and its connects reach the deadline.
    pub(super) fn connect(
        host: &str,
        port: u16,
        flag: &'a Flag,
        idle: Duration,
        clock: &'a Clock,
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let limits = Limits {
            flag,
            clock,
            deadline,
        };
        limits.check()?;
        let idle_end = clock.now() + idle;
        let connect_end = deadline.map_or(idle_end, |end| end.min(idle_end));
        let (sender, receiver) = mpsc::sync_channel(1);
        let address = (host.to_owned(), port);
        let timer = clock.clone();
        thread::Builder::new()
            .name("connect".into())
            .spawn(move || sender.send(open(address, connect_end, &timer)))
            .map_err(|_| Error::new("TransportSetup"))?;
        let socket = loop {
            limits.check()?;
            let remaining = connect_end.saturating_duration_since(clock.now());
            if remaining.is_zero() {
                return Err(Error::new("RequestTimeout"));
            }
            match receiver.recv_timeout(TICK.min(remaining)) {
                Ok(result) => {
                    limits.check()?;
                    if clock.now() >= connect_end {
                        return Err(Error::new("RequestTimeout"));
                    }
                    break result?;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Error::new("TransportFailed")),
            }
        };
        let failed = |_| Error::new("TransportFailed");
        socket.set_nodelay(true).map_err(failed)?;
        let tick = limits.wait(TICK)?;
        socket.set_read_timeout(Some(tick)).map_err(failed)?;
        socket.set_write_timeout(Some(tick)).map_err(failed)?;
        Ok(Self {
            inner: Inner::Plain(Socket { socket, limits }),
            idle,
            limits,
        })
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
            Inner::Plain(_) => Ok(()),
        })?;
        Ok(stream)
    }
    /// Runs `step` until it stops waiting, each wait bounded by the idle
    /// timeout. Successful operations also check the absolute bound, so a
    /// continuous trickle never resets the request's total lifetime.
    fn retry<T>(&mut self, mut step: impl FnMut(&mut Inner<'a>) -> io::Result<T>) -> io::Result<T> {
        let start = self.limits.clock.now();
        loop {
            self.check()?;
            let result = step(&mut self.inner);
            self.check()?;
            match result {
                Ok(value) => return Ok(value),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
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
        })
    }
}
impl Write for Stream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.retry(|inner| match inner {
            Inner::Plain(s) => s.write(buf),
            Inner::Tls(s) => s.write(buf),
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        self.retry(|inner| match inner {
            Inner::Plain(s) => s.flush(),
            Inner::Tls(s) => s.flush(),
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
fn open((host, port): (String, u16), deadline: Instant, clock: &Clock) -> Result<TcpStream> {
    let addresses: Vec<_> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|_| Error::new("LookupFailed"))?
        .collect();
    // Each address gets an equal share of the time left, so one that drops
    // packets (often IPv6) cannot use it all before the next is tried.
    for (index, address) in addresses.iter().enumerate() {
        let left = deadline.saturating_duration_since(clock.now());
        if left.is_zero() {
            return Err(Error::new("RequestTimeout"));
        }
        let share = left / (addresses.len() - index) as u32;
        if let Ok(socket) = TcpStream::connect_timeout(address, share) {
            if clock.now() >= deadline {
                return Err(Error::new("RequestTimeout"));
            }
            return Ok(socket);
        }
    }
    Err(Error::new("ConnectFailed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair<'a>(
        clock: &'a Clock,
        flag: &'a Flag,
        deadline: Option<Instant>,
    ) -> (Stream<'a>, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(TICK)).unwrap();
        socket.set_write_timeout(Some(TICK)).unwrap();
        peer.set_read_timeout(Some(crate::test_support::HANG))
            .unwrap();
        peer.set_write_timeout(Some(crate::test_support::HANG))
            .unwrap();
        let limits = Limits {
            flag,
            clock,
            deadline,
        };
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
    fn successful_repeated_io_does_not_extend_the_absolute_deadline() {
        let clock = Clock::test(None);
        let flag = Flag::new(false);
        let (mut stream, mut peer) =
            pair(&clock, &flag, Some(clock.now() + Duration::from_secs(30)));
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
        let (mut stream, _peer) = pair(&clock, &flag, Some(clock.now() + Duration::from_secs(30)));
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
        let (mut stream, mut peer) = pair(&clock, &flag, None);
        let mut byte = [0];
        for _ in 0..3 {
            clock.advance(Duration::from_secs(60));
            stream.write_all(b"w").unwrap();
            peer.read_exact(&mut byte).unwrap();
            peer.write_all(b"r").unwrap();
            stream.read_exact(&mut byte).unwrap();
            stream.flush().unwrap();
        }
        let limits = Limits {
            flag: &flag,
            clock: &clock,
            deadline: Some(clock.now() + Duration::from_millis(5)),
        };
        assert_eq!(limits.wait(TICK).unwrap(), Duration::from_millis(5));
        clock.advance(Duration::from_millis(5));
        assert_eq!(limits.wait(TICK).unwrap_err().name(), "RequestTimeout");
    }
}
