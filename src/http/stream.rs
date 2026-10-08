//! One connection, plain or TLS. Every read and write obeys the idle timeout
//! and the cancel flag: the socket wakes each tick so the flag is seen.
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

enum Inner {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}
pub(super) struct Stream<'a> {
    inner: Inner,
    flag: &'a Flag,
    idle: Duration,
    clock: &'a Clock,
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
    ) -> Result<Self> {
        let deadline = clock.now() + idle;
        let (sender, receiver) = mpsc::sync_channel(1);
        let address = (host.to_owned(), port);
        let timer = clock.clone();
        thread::Builder::new()
            .name("connect".into())
            .spawn(move || sender.send(open(address, deadline, &timer)))
            .map_err(|_| Error::new("TransportSetup"))?;
        let socket = loop {
            cancel::check(flag)?;
            match receiver.recv_timeout(TICK) {
                Ok(result) => break result?,
                Err(RecvTimeoutError::Timeout) if clock.now() < deadline => {}
                Err(RecvTimeoutError::Timeout) => return Err(Error::new("RequestTimeout")),
                Err(RecvTimeoutError::Disconnected) => return Err(Error::new("TransportFailed")),
            }
        };
        let failed = |_| Error::new("TransportFailed");
        socket.set_nodelay(true).map_err(failed)?;
        socket.set_read_timeout(Some(TICK)).map_err(failed)?;
        socket.set_write_timeout(Some(TICK)).map_err(failed)?;
        Ok(Self {
            inner: Inner::Plain(socket),
            flag,
            idle,
            clock,
        })
    }
    /// TLS over this connection, checked against `host`, once the handshake
    /// is done: a peer that fails it never sees a request byte.
    pub(super) fn tls(self, config: &Arc<ClientConfig>, host: &str) -> Result<Self> {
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
        // A tick that runs out mid-handshake resumes where it stopped.
        stream.retry(|inner| match inner {
            Inner::Tls(tls) => {
                while tls.conn.is_handshaking() {
                    tls.conn.complete_io(&mut tls.sock)?;
                }
                Ok(())
            }
            Inner::Plain(_) => Ok(()),
        })?;
        Ok(stream)
    }
    /// Runs `step` until it stops waiting, each wait bounded by the idle
    /// timeout. Transport errors keep only their kind: the detail can name
    /// the peer.
    fn retry<T>(&mut self, mut step: impl FnMut(&mut Inner) -> io::Result<T>) -> io::Result<T> {
        let start = self.clock.now();
        loop {
            cancel::check(self.flag)?;
            match step(&mut self.inner) {
                Ok(value) => return Ok(value),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if self.clock.since(start) >= self.idle {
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
            return Ok(socket);
        }
    }
    Err(Error::new("ConnectFailed"))
}
