//! One connection, plain or TLS. Every read and write obeys the idle timeout
//! and the cancel flag: the socket wakes each tick so the flag is seen.
use crate::{
    cancel::{self, Flag},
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
}

impl<'a> Stream<'a> {
    /// Resolves and connects on a helper thread, so neither a slow lookup nor
    /// a silent peer holds up cancellation. A thread left behind ends by the
    /// same deadline and drops its socket.
    pub(super) fn connect(host: &str, port: u16, flag: &'a Flag, idle: Duration) -> Result<Self> {
        let deadline = Instant::now() + idle;
        let (sender, receiver) = mpsc::sync_channel(1);
        let address = (bare(host).to_owned(), port);
        thread::Builder::new()
            .name("connect".into())
            .spawn(move || sender.send(open(address, deadline)))
            .map_err(|_| Error::new("TransportSetup"))?;
        let socket = loop {
            cancel::check(flag)?;
            match receiver.recv_timeout(TICK) {
                Ok(result) => break result?,
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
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
        })
    }
    /// TLS over this connection, checked against `host`. The handshake runs
    /// on first use, before any request byte leaves.
    pub(super) fn tls(self, config: &Arc<ClientConfig>, host: &str) -> Result<Self> {
        let Inner::Plain(socket) = self.inner else {
            return Err(Error::new("TransportFailed"));
        };
        let name = ServerName::try_from(bare(host).to_owned())
            .map_err(|_| Error::new("InvalidEndpoint"))?;
        let connection = ClientConnection::new(config.clone(), name)
            .map_err(|_| Error::new("TransportSetup"))?;
        Ok(Self {
            inner: Inner::Tls(Box::new(StreamOwned::new(connection, socket))),
            ..self
        })
    }
    /// Runs `step` until it stops waiting, each wait bounded by the idle
    /// timeout. Transport errors lose their detail: it can name the peer.
    fn retry<T>(&mut self, mut step: impl FnMut(&mut Inner) -> io::Result<T>) -> io::Result<T> {
        let start = Instant::now();
        loop {
            cancel::check(self.flag)?;
            match step(&mut self.inner) {
                Ok(value) => return Ok(value),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if start.elapsed() >= self.idle {
                        return Err(Error::new("RequestTimeout").into());
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(Error::new("TransportFailed").into()),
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

fn open((host, port): (String, u16), deadline: Instant) -> Result<TcpStream> {
    let addresses = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|_| Error::new("TransportFailed"))?;
    for address in addresses {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::new("RequestTimeout"));
        }
        if let Ok(socket) = TcpStream::connect_timeout(&address, left) {
            return Ok(socket);
        }
    }
    Err(Error::new("TransportFailed"))
}
/// A host without the brackets of an IPv6 address.
fn bare(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}
