//! A minimal HTTP/1.1 server: one request per connection, no TLS, no
//! keep-alive and no compression. The request head and every body read are
//! bounded, and a connection that stops talking is dropped.
use lh_core::error::{Error, Result};
use lh_core::text;
use lh_host::file;
use serde::Serialize;
use std::{
    cell::Cell,
    io::{self, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::{UnixListener, UnixStream},
    },
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// The bytes of a request line and its headers together, and how many headers.
const HEAD_LIMIT: usize = 8 * 1024;
const HEADERS: usize = 32;
/// Encoded request bytes: JSON can escape each decoded UTF-8 byte as six
/// bytes, plus the existing envelope. The decoded prompt limit stays unchanged.
pub(super) const BODY_LIMIT: usize = 6 * lh_core::conversation::PROMPT_LIMIT + 4 * 1024;
/// The absolute allowance for each ingress phase, and the finite stall bound for writes.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Connections answered at once, after which further ones are refused. A browser
/// holds one open for the event stream.
const CONNECTIONS: usize = 16;

/// Only concrete transports: local TCP or a private same-host proxy socket.
pub(super) enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
}
impl From<TcpStream> for Stream {
    fn from(stream: TcpStream) -> Self {
        Self::Tcp(stream)
    }
}
impl Read for Stream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(bytes),
            Self::Unix(stream) => stream.read(bytes),
        }
    }
}
impl Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(bytes),
            Self::Unix(stream) => stream.write(bytes),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.flush(),
            Self::Unix(stream) => stream.flush(),
        }
    }
}
impl AsRawFd for Stream {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Tcp(stream) => stream.as_raw_fd(),
            Self::Unix(stream) => stream.as_raw_fd(),
        }
    }
}
impl Stream {
    fn prepare(&self) -> Result<()> {
        match self {
            Self::Tcp(stream) => {
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(TIMEOUT))?;
                stream.set_write_timeout(Some(TIMEOUT))?;
            }
            Self::Unix(stream) => {
                lh_host::socket::peer(stream)?;
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(TIMEOUT))?;
                stream.set_write_timeout(Some(TIMEOUT))?;
            }
        }
        Ok(())
    }
    fn shutdown(&self) {
        let _ = match self {
            Self::Tcp(stream) => stream.shutdown(Shutdown::Write),
            Self::Unix(stream) => stream.shutdown(Shutdown::Write),
        };
    }
}
pub(super) enum Listener {
    Tcp(TcpListener),
    Local {
        ipv4: TcpListener,
        ipv6: Option<TcpListener>,
        ipv6_first: bool,
    },
    Unix(UnixListener),
}
impl From<TcpListener> for Listener {
    fn from(listener: TcpListener) -> Self {
        Self::Tcp(listener)
    }
}
impl AsRawFd for Listener {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Tcp(listener) => listener.as_raw_fd(),
            Self::Local { ipv4, .. } => ipv4.as_raw_fd(),
            Self::Unix(listener) => listener.as_raw_fd(),
        }
    }
}
impl Listener {
    fn nonblocking(&self) -> io::Result<()> {
        match self {
            Self::Tcp(listener) => listener.set_nonblocking(true),
            Self::Local { ipv4, ipv6, .. } => {
                ipv4.set_nonblocking(true)?;
                if let Some(ipv6) = ipv6 {
                    ipv6.set_nonblocking(true)?;
                }
                Ok(())
            }
            Self::Unix(listener) => listener.set_nonblocking(true),
        }
    }
    fn accept(&mut self) -> io::Result<Stream> {
        match self {
            Self::Tcp(listener) => listener.accept().map(|(stream, _)| Stream::Tcp(stream)),
            Self::Local {
                ipv4,
                ipv6,
                ipv6_first,
            } => {
                let Some(ipv6) = ipv6 else {
                    return ipv4.accept().map(|(stream, _)| Stream::Tcp(stream));
                };
                *ipv6_first = !*ipv6_first;
                let (first, second) = if *ipv6_first {
                    (ipv6, ipv4)
                } else {
                    (ipv4, ipv6)
                };
                match first.accept() {
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => second.accept(),
                    result => result,
                }
                .map(|(stream, _)| Stream::Tcp(stream))
            }
            Self::Unix(listener) => listener.accept().map(|(stream, _)| Stream::Unix(stream)),
        }
    }
}

pub(super) struct Request {
    pub(super) method: String,
    pub(super) target: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}
impl Request {
    pub(super) fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        let mut found = (self.headers.iter()).filter(|(key, _)| key == name);
        let value = found.next()?.1.as_str();
        found.next().is_none().then_some(value)
    }
    /// The query's `name` value, as written: every value lh reads is a number or a
    /// plain name, so nothing is percent-decoded.
    pub(super) fn query(&self, name: &str) -> Option<&str> {
        let query = self.target.split_once('?')?.1;
        let mut values = (query.split('&'))
            .filter_map(|pair| pair.split_once('='))
            .filter(|(key, _)| *key == name)
            .map(|(_, value)| value);
        let value = values.next()?;
        values.next().is_none().then_some(value)
    }
}
/// Whether the client has closed its end: a stream that is readable and holds
/// nothing is gone, and nothing more would reach it.
pub(super) fn gone(stream: &Stream) -> bool {
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid descriptor in pollfd storage this call owns.
    let ready = unsafe { libc::poll(&mut fd, 1, 0) };
    if ready <= 0 {
        return false;
    }
    let mut byte = 0u8;
    // SAFETY: a valid connected descriptor and one writable byte; neither
    // transport consumes input, and MSG_DONTWAIT prevents a blocking peek.
    unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&mut byte as *mut u8).cast(),
            1,
            libc::MSG_PEEK | libc::MSG_DONTWAIT,
        ) == 0
    }
}

/// One request and the connection to answer on: the whole response, its head
/// included, belongs to the handler.
pub(super) type Handler = dyn Fn(Request, Stream) + Send + Sync;
/// Checks access from the head before anything allocates or waits for a body.
pub(super) type Gate = dyn Fn(&Request) -> Result<()> + Send + Sync;

/// Bounded accepts stay independent of maintenance: slow metadata cannot block a
/// new connection, and neither loop needs an idle polling interval.
pub(super) fn listen(
    mut listener: Listener,
    stop: &lh_host::cancel::Flag,
    handle: Arc<Handler>,
    gate: Arc<Gate>,
    maintenance: &lh_host::clock::Wake,
    tick: &(dyn Fn() -> Option<Duration> + Sync),
) -> Result<()> {
    listener.nonblocking()?;
    serving(stop, maintenance, tick, || {
        accept_loop(&mut listener, stop, handle, gate)
    })
}
/// Wake and join maintenance on BOTH cancellation and an accept-loop failure.
fn serving(
    stop: &lh_host::cancel::Flag,
    maintenance: &lh_host::clock::Wake,
    tick: &(dyn Fn() -> Option<Duration> + Sync),
    accept: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // The event registers before either loop's final check, and no subscriber
    // drains this sticky shared event.
    let cancelled = stop.wake_fd()?;
    let done = AtomicBool::new(false);
    struct End<'a>(&'a AtomicBool, &'a lh_host::clock::Wake);
    impl Drop for End<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            self.1.poke();
        }
    }
    thread::scope(|scope| {
        scope.spawn(|| {
            maintain(stop, &done, tick, |until| {
                maintenance.wait_on(&[cancelled], until);
            })
        });
        let _end = End(&done, maintenance);
        accept()
    })
}
/// Sleeps until a lifecycle or cancel event, or the nearest disconnected recipient
/// deadline. With no due capability there is no periodic maintenance wake.
pub(super) fn maintain(
    stop: &lh_host::cancel::Flag,
    done: &AtomicBool,
    tick: &dyn Fn() -> Option<Duration>,
    mut wait: impl FnMut(Option<Duration>),
) {
    while !done.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
        let due = tick();
        if !done.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
            wait(due);
        }
    }
}
fn accept_loop(
    listener: &mut Listener,
    stop: &lh_host::cancel::Flag,
    handle: Arc<Handler>,
    gate: Arc<Gate>,
) -> Result<()> {
    let cancelled = stop.wake_fd()?;
    let live = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok(stream) if live.load(Ordering::Relaxed) >= CONNECTIONS => {
                let _ = refuse(stream);
            }
            Ok(stream) => {
                live.fetch_add(1, Ordering::Relaxed);
                let (handle, gate, counted) =
                    (Arc::clone(&handle), Arc::clone(&gate), Arc::clone(&live));
                let spawned = thread::Builder::new().name("http".into()).spawn(move || {
                    let _ = one(stream, &*handle, &*gate);
                    counted.fetch_sub(1, Ordering::Relaxed);
                });
                if spawned.is_err() {
                    live.fetch_sub(1, Ordering::Relaxed);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait(listener, cancelled)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Sleeps until a listener is ready or cancellation is published. There is no
/// deadline while no request exists, because ingress keeps its own finite bounds.
fn wait(listener: &Listener, cancelled: RawFd) -> Result<()> {
    let mut fds = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: match listener {
                Listener::Local {
                    ipv6: Some(listener),
                    ..
                } => listener.as_raw_fd(),
                _ => -1,
            },
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: cancelled,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: initialized pollfds, owned live descriptors or ignored -1.
    // The cancellation fd is borrowed and must remain level-readable.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
    match ready {
        -1 => {
            let error = io::Error::last_os_error();
            // A signal is not a failure, because the stop flag decides.
            match error.kind() {
                io::ErrorKind::Interrupted => Ok(()),
                _ => Err(error.into()),
            }
        }
        _ => Ok(()),
    }
}
/// A productive drip cannot renew the request allowance: each actual socket read
/// uses the remaining absolute budget, including refills inside BufReader.
struct Ingress<'a> {
    stream: &'a mut Stream,
    deadline: &'a Cell<Instant>,
    now: &'a dyn Fn() -> Instant,
}
fn remaining(deadline: Instant, now: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "request deadline"))
}
impl Read for Ingress<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let left = remaining(self.deadline.get(), (self.now)())?;
        match self.stream {
            Stream::Tcp(s) => s.set_read_timeout(Some(left))?,
            Stream::Unix(s) => s.set_read_timeout(Some(left))?,
        }
        let read = self.stream.read(bytes)?;
        remaining(self.deadline.get(), (self.now)())?;
        Ok(read)
    }
}
fn one(mut stream: Stream, handle: &Handler, gate: &Gate) -> Result<()> {
    // On macOS accept inherits the listener's nonblocking mode, so request reads
    // use timeouts instead of WouldBlock: a header may arrive in pieces.
    stream.prepare()?;
    let deadline = Cell::new(Instant::now() + TIMEOUT);
    let mut ingress = Ingress {
        stream: &mut stream,
        deadline: &deadline,
        now: &Instant::now,
    };
    let request = match read_phases(&mut ingress, gate, || {
        deadline.set(Instant::now() + TIMEOUT)
    }) {
        Ok(request) => request,
        Err(error) => {
            let _ = json(
                &mut stream,
                error.class().http_status(),
                &serde_json::json!({"error": error.name()}),
            );
            return Err(error);
        }
    };
    handle(request, stream);
    Ok(())
}
fn refuse(mut stream: Stream) -> Result<()> {
    stream.prepare()?;
    reply(
        &mut stream,
        503,
        "application/json",
        b"{\"error\":\"TooManyConnections\"}",
    )
}

/// One request: its line, its headers, and its body.
#[cfg(test)]
pub(super) fn read(
    stream: &mut impl Read,
    gate: &dyn Fn(&Request) -> Result<()>,
) -> Result<Request> {
    read_phases(stream, gate, || {})
}
fn read_phases(
    stream: &mut impl Read,
    gate: &dyn Fn(&Request) -> Result<()>,
    body_start: impl FnOnce(),
) -> Result<Request> {
    let mut reader = BufReader::new(stream);
    let mut head = Vec::new();
    let (method, target, headers) = loop {
        let line = file::line(&mut reader, HEAD_LIMIT + 1 - head.len())?;
        if line.is_empty() {
            return Err(Error::new("InvalidRequest"));
        }
        head.extend_from_slice(&line);
        if head.len() > HEAD_LIMIT {
            return Err(Error::new("RequestTooLong"));
        }
        // httparse skips leading empty lines; this server rejects them.
        if matches!(head.first(), Some(b'\r' | b'\n')) {
            return Err(Error::new("InvalidRequest"));
        }
        let mut slots = [httparse::EMPTY_HEADER; HEADERS];
        let mut parsed = httparse::Request::new(&mut slots);
        let status = parsed.parse(&head).map_err(|error| {
            Error::new(match error {
                httparse::Error::TooManyHeaders => "RequestTooLong",
                _ => "InvalidRequest",
            })
        })?;
        if status.is_partial() {
            if head.len() == HEAD_LIMIT {
                return Err(Error::new("RequestTooLong"));
            }
            continue;
        }
        let method = parsed.method.ok_or(Error::new("InvalidRequest"))?;
        let target = parsed.path.ok_or(Error::new("InvalidRequest"))?;
        // The byte limits and the no-controls target policy stay local to this server.
        if !text::valid(method, 16)
            || !text::valid(target, 2048)
            || target.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(Error::new("InvalidRequest"));
        }
        let headers = parsed
            .headers
            .iter()
            .map(|header| {
                let value =
                    std::str::from_utf8(header.value).map_err(|_| Error::new("InvalidRequest"))?;
                Ok((
                    header.name.to_ascii_lowercase(),
                    value.trim_matches([' ', '\t']).to_owned(),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        break (method.to_owned(), target.to_owned(), headers);
    };
    // The raw head is released before the body is allocated.
    drop(head);
    let mut length = None;
    for (name, value) in &headers {
        if name == "transfer-encoding" {
            // Chunked and other transfer codings are refused, even when a length is present.
            return Err(Error::new("InvalidRequest"));
        }
        if name == "content-length" {
            // A content length is a single decimal field: no duplicate, sign, list or Unicode OWS.
            if length.is_some()
                || value.is_empty()
                || !value.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(Error::new("InvalidRequest"));
            }
            length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| Error::new("InvalidRequest"))?,
            );
        }
    }
    let length = length.unwrap_or(0);
    let mut request = Request {
        method,
        target,
        headers,
        body: Vec::new(),
    };
    gate(&request)?;
    if length > BODY_LIMIT {
        return Err(Error::new("BodyTooLong"));
    }
    body_start();
    let mut body = vec![0; length];
    reader
        .read_exact(&mut body)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => Error::new("InvalidRequest"),
            _ => error.into(),
        })?;
    request.body = body;
    Ok(request)
}

/// The policy every response that is not a page gets: it loads nothing and cannot
/// be framed or run a worker.
const DEFAULT_POLICY: &str = "frame-ancestors 'none'; worker-src 'none'";
/// The policy the browser bundle's page and assets get: no inline script or
/// style, no worker, no frame, and the module may instantiate WebAssembly.
/// `script-src 'self'` is why the page carries no inline script at all.
pub(super) const APP_POLICY: &str = "default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; \
     style-src 'self'; connect-src 'self'; worker-src 'none'; frame-ancestors 'none'; \
     object-src 'none'; base-uri 'none'; form-action 'none'";

pub(super) fn reply(
    stream: &mut Stream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    response(stream, status, content_type, body, DEFAULT_POLICY, "")
}
fn response(
    stream: &mut Stream,
    status: u16,
    content_type: &str,
    body: &[u8],
    policy: &str,
    extra: &str,
) -> Result<()> {
    cached_response(
        stream,
        status,
        content_type,
        body,
        policy,
        extra,
        "no-store",
    )
}
fn cached_response(
    stream: &mut Stream,
    status: u16,
    content_type: &str,
    body: &[u8],
    policy: &str,
    extra: &str,
    cache: &str,
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\
         cache-control: {cache}\r\nx-content-type-options: nosniff\r\n\
         content-security-policy: {policy}\r\nx-frame-options: DENY\r\n\
         referrer-policy: no-referrer\r\n{extra}connection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    stream.shutdown();
    Ok(())
}
/// Serves the page the portable core runs in: its own modules, its own stylesheet
/// and the one stream it reads. Nothing is inline, so nothing needs a hash.
pub(super) fn app(stream: &mut Stream, page: &str) -> Result<()> {
    response(
        stream,
        200,
        "text/html; charset=utf-8",
        page.as_bytes(),
        APP_POLICY,
        "",
    )
}
/// The response is immutable only because the URL includes the whole bundle's content hash.
pub(super) fn asset(
    stream: &mut Stream,
    content_type: &str,
    body: &[u8],
    cached: Option<&str>,
) -> Result<()> {
    let etag = format!("\"{}\"", lh_core::digest::hex(&file::sha256(body)));
    let unchanged = cached.is_some_and(|values| {
        values
            .split(',')
            .any(|s| s.trim() == etag || s.trim() == "*")
    });
    cached_response(
        stream,
        if unchanged { 304 } else { 200 },
        content_type,
        if unchanged { &[] } else { body },
        APP_POLICY,
        &format!("etag: {etag}\r\n"),
        "private, max-age=31536000, immutable",
    )
}
/// A bundle file this build does not carry: one line saying so, under the same
/// policy, and never a page that could run something.
pub(super) fn missing_asset(stream: &mut Stream, note: &str) -> Result<()> {
    response(
        stream,
        501,
        "text/plain; charset=utf-8",
        note.as_bytes(),
        APP_POLICY,
        "",
    )
}
pub(super) fn json(stream: &mut Stream, status: u16, value: &impl Serialize) -> Result<()> {
    reply(
        stream,
        status,
        "application/json",
        &serde_json::to_vec(value)?,
    )
}
/// The head of the authority's event stream. It names the schema it speaks, so a
/// client that reads a newer one knows what it is reading.
pub(super) fn view_events(stream: &mut Stream) -> Result<()> {
    stream_head(stream, Some("lh-wire-1"))
}
fn stream_head(stream: &mut Stream, wire: Option<&str>) -> Result<()> {
    let wire = match wire {
        Some(wire) => format!("x-lh-wire: {wire}\r\n"),
        None => String::new(),
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
         cache-control: no-store\r\nx-accel-buffering: no\r\n\
         x-content-type-options: nosniff\r\ncontent-security-policy: {DEFAULT_POLICY}\r\n\
         x-frame-options: DENY\r\nreferrer-policy: no-referrer\r\n{wire}connection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    stream.flush()?;
    Ok(())
}
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        303 => "See Other",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StopOnDrop<'a>(&'a lh_host::cancel::Flag);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    fn parse(bytes: &[u8]) -> Result<Request> {
        read(&mut io::Cursor::new(bytes), &|_| Ok(()))
    }
    fn refused(bytes: &[u8]) -> &'static str {
        parse(bytes).err().unwrap().name()
    }
    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (client, listener.accept().unwrap().0)
    }

    #[test]
    fn ingress_deadline_accepts_the_last_tick_and_refuses_the_boundary() {
        let clock = lh_host::clock::Clock::test(None);
        let deadline = clock.now() + TIMEOUT;

        clock.advance(TIMEOUT - Duration::from_millis(1));
        assert_eq!(
            remaining(deadline, clock.now()).unwrap(),
            Duration::from_millis(1)
        );

        clock.advance(Duration::from_millis(1));
        assert_eq!(
            remaining(deadline, clock.now()).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );

        clock.advance(Duration::from_millis(1));
        assert_eq!(
            remaining(deadline, clock.now()).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn productive_drip_reads_do_not_renew_the_absolute_ingress_deadline() {
        let (mut peer, accepted) = pair();
        peer.write_all(b"abcdef").unwrap();
        let start = lh_host::clock::Clock::test(None).now();
        let ticks = Cell::new(0);
        let now = || {
            let tick = ticks.get();
            ticks.set(tick + 1);
            start + Duration::from_secs(tick)
        };
        let deadline = Cell::new(start + Duration::from_secs(5));
        let mut stream = Stream::Tcp(accepted);
        let mut ingress = Ingress {
            stream: &mut stream,
            deadline: &deadline,
            now: &now,
        };
        let mut byte = [0];
        assert_eq!(ingress.read(&mut byte).unwrap(), 1);
        assert_eq!(byte[0], b'a');
        assert_eq!(ingress.read(&mut byte).unwrap(), 1);
        assert_eq!(byte[0], b'b');
        assert_eq!(
            ingress.read(&mut byte).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(deadline.get(), start + Duration::from_secs(5));
    }

    #[test]
    fn local_accepts_both_families_without_starving_either() {
        let bound = crate::local::Bound::bind(0).unwrap();
        let port = bound.ipv4.local_addr().unwrap().port();
        let ipv6 = bound.ipv6.as_ref().map(|_| {
            TcpStream::connect_timeout(
                &std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)),
                lh_testkit::HANG,
            )
            .unwrap()
        });
        let _ipv4 =
            TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), lh_testkit::HANG).unwrap();
        // connect() returning does not guarantee accept-queue readiness on both
        // families yet, so assert fairness only after both queues are ready.
        for socket in std::iter::once(&bound.ipv4).chain(bound.ipv6.iter()) {
            let mut ready = libc::pollfd {
                fd: socket.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized pollfd lives for the entire bounded call.
            let count = unsafe {
                libc::poll(
                    &mut ready,
                    1,
                    lh_testkit::HANG.as_millis().try_into().unwrap(),
                )
            };
            assert_eq!(count, 1, "loopback connection did not reach accept queue");
            assert_ne!(ready.revents & libc::POLLIN, 0);
        }
        let mut listener = Listener::Local {
            ipv4: bound.ipv4,
            ipv6: bound.ipv6,
            ipv6_first: false,
        };
        listener.nonblocking().unwrap();
        let first = listener.accept().unwrap();
        let Stream::Tcp(first) = first else {
            unreachable!()
        };
        if ipv6.is_some() {
            assert!(first.peer_addr().unwrap().is_ipv6());
            let Stream::Tcp(second) = listener.accept().unwrap() else {
                unreachable!()
            };
            assert!(second.peer_addr().unwrap().is_ipv4());
        } else {
            assert!(first.peer_addr().unwrap().is_ipv4());
        }
    }

    #[test]
    fn escaped_prompt_json_fits_the_exact_encoded_ingress_boundary() {
        assert_eq!(BODY_LIMIT, 1_576_960);
        let text = "\u{0001}".repeat(lh_core::conversation::PROMPT_LIMIT);
        let encoded = serde_json::to_vec(&serde_json::json!({
            "text": text,
            "target": {"incarnation": "literal", "run": null, "seen": 19}
        }))
        .unwrap();
        assert!(encoded.len() > lh_core::conversation::PROMPT_LIMIT + 4096);
        assert!(encoded.len() < BODY_LIMIT - 1);
        for size in [BODY_LIMIT - 1, BODY_LIMIT, BODY_LIMIT + 1] {
            let mut request =
                format!("POST /s/literal/prompt HTTP/1.1\r\ncontent-length: {size}\r\n\r\n")
                    .into_bytes();
            if size > BODY_LIMIT {
                // No body is sent, because the encoded bound must decide before any body read.
                assert_eq!(refused(&request), "BodyTooLong");
                continue;
            }
            let mut body = encoded.clone();
            body.resize(size, b' ');
            request.extend_from_slice(&body);
            let accepted = parse(&request).unwrap();
            assert_eq!(accepted.body.len(), size);
            let decoded: serde_json::Value = serde_json::from_slice(&accepted.body).unwrap();
            assert_eq!(decoded["text"].as_str(), Some(text.as_str()));
            assert!(lh_core::text::valid(
                decoded["text"].as_str().unwrap(),
                lh_core::conversation::PROMPT_LIMIT
            ));
        }
    }

    #[test]
    fn denied_heads_never_allocate_or_wait_for_a_body() {
        for length in [1, BODY_LIMIT, BODY_LIMIT + 1] {
            // No body is supplied, because authentication decides, not EOF or size.
            let head =
                format!("POST /s/private/prompt HTTP/1.1\r\ncontent-length: {length}\r\n\r\n");
            let denied = read(&mut io::Cursor::new(head), &|request| {
                assert!(request.body.is_empty());
                Err(Error::new("Unauthorized"))
            });
            assert_eq!(denied.err().unwrap().name(), "Unauthorized");
        }
        assert_eq!(Error::new("Unauthorized").class().http_status(), 401);
    }

    #[test]
    fn maintenance_has_no_idle_due_time_and_cancellation_needs_no_final_tick() {
        let stop = lh_host::cancel::Flag::new(false);
        let done = AtomicBool::new(false);
        let ticks = Cell::new(0);
        let waits = Cell::new(0);
        maintain(
            &stop,
            &done,
            &|| {
                ticks.set(ticks.get() + 1);
                None
            },
            |until| {
                assert_eq!(until, None, "idle maintenance may not invent an interval");
                waits.set(waits.get() + 1);
                assert_eq!(ticks.get(), waits.get(), "no work between lifecycle waits");
                if waits.get() == 2 {
                    stop.store(true, Ordering::Release);
                }
            },
        );
        assert_eq!((ticks.get(), waits.get()), (2, 2));
        maintain(&stop, &done, &|| panic!("already stopped"), |_| {
            panic!("already stopped")
        });
    }

    #[test]
    fn maintenance_rearms_deadlines_and_a_wake_between_tick_and_wait_is_not_lost() {
        let clock = lh_host::clock::Clock::test(None);
        let wake = lh_host::clock::Wake::new().unwrap();
        let stop = lh_host::cancel::Flag::new(false);
        let done = AtomicBool::new(false);
        let deadline = Cell::new(None::<u64>);
        let waits = Cell::new(0);
        maintain(
            &stop,
            &done,
            &|| {
                let now = clock.moment().millis();
                if deadline.get().is_some_and(|deadline| deadline <= now) {
                    deadline.set(None);
                }
                deadline.get().map(|end| Duration::from_millis(end - now))
            },
            |due| {
                waits.set(waits.get() + 1);
                match waits.get() {
                    1 => {
                        assert_eq!(due, None);
                        // This inserts a deadline after the idle tick and before the untimed wait.
                        deadline.set(Some(300_000));
                        wake.poke();
                    }
                    2 => {
                        assert_eq!(due, Some(Duration::from_secs(300)));
                        assert_eq!(clock.moment().millis(), 0);
                        // A renewal after the old deadline was captured must wake without
                        // consuming time and then rearm at the new deadline.
                        deadline.set(Some(600_000));
                        wake.poke();
                    }
                    3 => {
                        assert_eq!(due, Some(Duration::from_secs(600)));
                        assert_eq!(clock.moment().millis(), 0);
                    }
                    4 => {
                        assert_eq!(due, None, "last expiry restores an untimed wait");
                        assert_eq!(clock.moment().millis(), 600_000);
                        stop.store(true, Ordering::Release);
                        return;
                    }
                    _ => panic!("unexpected maintenance interval"),
                }
                let until = due.map(|due| {
                    lh_core::Moment::from_millis(
                        clock.moment().millis() + u64::try_from(due.as_millis()).unwrap(),
                    )
                });
                clock.wait_on(&wake, &[], until);
            },
        );
        assert_eq!(waits.get(), 4);
        maintain(
            &lh_host::cancel::Flag::new(false),
            &done,
            &|| {
                done.store(true, Ordering::Release);
                Some(Duration::from_secs(300))
            },
            |_| panic!("cancelled before waiting"),
        );
    }

    #[test]
    fn maintenance_ticks_only_at_startup_and_after_an_explicit_wake() {
        use std::sync::mpsc;
        let stop = lh_host::cancel::Flag::new(false);
        let wake = lh_host::clock::Wake::new().unwrap();
        let ticks = AtomicUsize::new(0);
        let (sent, received) = mpsc::channel();
        let tick = || {
            sent.send(ticks.fetch_add(1, Ordering::SeqCst) + 1).unwrap();
            None
        };
        serving(&stop, &wake, &tick, || {
            assert_eq!(received.recv_timeout(lh_testkit::HANG).unwrap(), 1);
            assert!(
                received.try_recv().is_err(),
                "idle work must not schedule another tick"
            );
            wake.poke();
            assert_eq!(received.recv_timeout(lh_testkit::HANG).unwrap(), 2);
            stop.store(true, Ordering::Release);
            Ok(())
        })
        .unwrap();
        assert_eq!(ticks.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn slow_maintenance_cannot_block_accepts_or_the_sixteen_connection_refusal() {
        use std::sync::{Mutex, mpsc};
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        // No headers: all sixteen admitted workers remain occupied.
        let mut peers: Vec<_> = (0..CONNECTIONS + 2)
            .map(|_| TcpStream::connect(address).unwrap())
            .collect();
        let stop = lh_host::cancel::Flag::new(false);
        let wake = lh_host::clock::Wake::new().unwrap();
        let (entered, maintenance_entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let released = Mutex::new(released);
        let tick = || {
            entered.send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(lh_testkit::HANG)
                .unwrap();
            None
        };
        thread::scope(|scope| {
            let _stop = StopOnDrop(&stop);
            let handler: Arc<Handler> = Arc::new(|_, _| panic!("fixture sends no headers"));
            let worker = scope.spawn(|| {
                listen(
                    listener.into(),
                    &stop,
                    handler,
                    Arc::new(|_| Ok(())),
                    &wake,
                    &tick,
                )
            });
            maintenance_entered.recv_timeout(lh_testkit::HANG).unwrap();
            for peer in &mut peers[CONNECTIONS..] {
                peer.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
                let mut response = String::new();
                peer.read_to_string(&mut response).unwrap();
                assert!(response.starts_with("HTTP/1.1 503 "), "{response}");
            }
            stop.store(true, Ordering::Release);
            release.send(()).unwrap();
            worker.join().unwrap().unwrap();
        });
    }

    #[test]
    fn accept_failure_wakes_and_joins_maintenance_without_cancelling_the_flag() {
        use std::sync::mpsc;
        let stop = lh_host::cancel::Flag::new(false);
        let wake = lh_host::clock::Wake::new().unwrap();
        let (entered, ready) = mpsc::channel();
        let error = serving(
            &stop,
            &wake,
            &|| {
                entered.send(()).unwrap();
                None
            },
            || {
                ready.recv_timeout(lh_testkit::HANG).unwrap();
                Err(Error::new("SyntheticAcceptFailure"))
            },
        )
        .unwrap_err();
        assert_eq!(error.name(), "SyntheticAcceptFailure");
        assert!(!stop.load(Ordering::Acquire));
    }

    #[test]
    fn empty_tcp_and_unix_listeners_stop_without_a_dummy_connection() {
        use std::sync::mpsc;
        let dir = lh_testkit::tempdir();
        let listeners = [
            Listener::Tcp(TcpListener::bind(("127.0.0.1", 0)).unwrap()),
            Listener::Unix(UnixListener::bind(dir.path().join("http.sock")).unwrap()),
        ];
        for listener in listeners {
            let stop = Arc::new(lh_host::cancel::Flag::new(false));
            let _stop = StopOnDrop(&stop);
            let flag = stop.clone();
            let wake = lh_host::clock::Wake::new().unwrap();
            let (entered, ready) = mpsc::channel();
            let (finished, result) = mpsc::channel();
            let worker = thread::spawn(move || {
                let tick = || {
                    entered.send(()).unwrap();
                    Some(Duration::from_secs(300))
                };
                let answer = listen(
                    listener,
                    &flag,
                    Arc::new(|_, _| {}),
                    Arc::new(|_| Ok(())),
                    &wake,
                    &tick,
                );
                finished.send(answer).unwrap();
            });
            ready.recv_timeout(lh_testkit::HANG).unwrap();
            stop.store(true, Ordering::Release);
            result.recv_timeout(lh_testkit::HANG).unwrap().unwrap();
            worker.join().unwrap();
            // Neither listener nor maintenance may drain another subscriber's stop.
            let mut fd = libc::pollfd {
                fd: stop.wake_fd().unwrap(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one initialized descriptor borrowed from the live Flag.
            assert_eq!(unsafe { libc::poll(&mut fd, 1, 0) }, 1);
        }
    }

    #[test]
    fn local_wait_observes_each_listener_and_leaves_cancellation_sticky() {
        let bound = crate::local::Bound::bind(0).unwrap();
        let ipv4 = bound.ipv4.local_addr().unwrap();
        let ipv6 = bound
            .ipv6
            .as_ref()
            .map(|listener| listener.local_addr().unwrap());
        let mut listener = Listener::Local {
            ipv4: bound.ipv4,
            ipv6: bound.ipv6,
            ipv6_first: false,
        };
        listener.nonblocking().unwrap();
        let stop = lh_host::cancel::Flag::new(false);
        let cancelled = stop.wake_fd().unwrap();
        for address in Some(ipv4).into_iter().chain(ipv6) {
            let _peer = TcpStream::connect(address).unwrap();
            wait(&listener, cancelled).unwrap();
            let Stream::Tcp(accepted) = listener.accept().unwrap() else {
                panic!("TCP listener")
            };
            assert_eq!(accepted.local_addr().unwrap(), address);
        }
        stop.store(true, Ordering::Release);
        wait(&listener, cancelled).unwrap();
        wait(&listener, cancelled).unwrap();
        assert!(stop.load(Ordering::Acquire));
    }

    #[test]
    fn malformed_request_heads_are_rejected_without_normalizing_them() {
        for request in [
            &b"G(ET / HTTP/1.1\r\n\r\n"[..],
            b"GET / HTTP/1.9junk\r\n\r\n",
            b"GET / HTTP/1.2\r\n\r\n",
            b"\r\nGET / HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nhost : localhost\r\n\r\n",
            b"GET / HTTP/1.1\r\n: empty\r\n\r\n",
            b"GET / HTTP/1.1\r\n host: localhost\r\n\r\n",
            b"GET / HTTP/1.1\r\n\thost: localhost\r\n\r\n",
            b"GET / HTTP/1.1\r\nx: a\x01b\r\n\r\n",
            b"GET / HTTP/1.1\r\nx: a\x7fb\r\n\r\n",
            b"GET / HTTP/1.1\r\r\n\r\n",
            b"GET / HTTP/1.1\r\nx: a\r\r\n\r\n",
            b"GET /\tpath HTTP/1.1\r\n\r\n",
            b"GET /\x7fpath HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nx: \xff\r\n\r\n",
        ] {
            assert_eq!(refused(request), "InvalidRequest", "{request:?}");
        }
    }

    #[test]
    fn ambiguous_or_unsupported_body_framing_is_rejected() {
        for fields in [
            "content-length: 0\r\ncontent-length: 0",
            "content-length: 0\r\nContent-Length: 5",
            "transfer-encoding: chunked",
            "transfer-encoding:",
            "transfer-encoding: identity",
            "content-length: 0\r\ntransfer-encoding: chunked",
            "content-length: +0",
            "content-length: -1",
            "content-length:",
            "content-length: 0,0",
            "content-length: \u{a0}0",
            "content-length: 0\u{85}",
            "content-length: 9999999999999999999999999999999999999999999999",
        ] {
            let request = format!("POST /cancel HTTP/1.1\r\n{fields}\r\n\r\n");
            assert_eq!(refused(request.as_bytes()), "InvalidRequest", "{fields}");
        }
    }

    #[test]
    fn raw_destinations_duplicate_guards_and_supported_bodies_are_preserved() {
        for target in [
            "/cancel#ignored",
            "/view?from=7#raw",
            "http://localhost/cancel",
            "/a/../%63ancel",
            "/é",
        ] {
            let request = format!(
                "POST {target} HTTP/1.1\r\nHost: localhost\r\nhost: duplicate\r\nx: \t é \t\r\ncontent-length: \t003 \t\r\n\r\nabc"
            );
            let parsed = parse(request.as_bytes()).unwrap();
            assert_eq!(parsed.target, target);
            assert_eq!(
                parsed.header("host"),
                None,
                "duplicates stay visible to the guard"
            );
            let hosts = parsed.headers.iter().filter(|(name, _)| name == "host");
            assert_eq!(hosts.count(), 2);
            assert_eq!(parsed.header("x"), Some("é"));
            assert_eq!(parsed.body, b"abc");
        }
        for request in [
            &b"POST /cancel HTTP/1.1\r\n\r\n"[..],
            b"GET / HTTP/1.0\r\n\r\n",
            b"GET / HTTP/1.1\nx: yes\n\n",
        ] {
            assert!(parse(request).unwrap().body.is_empty());
        }
    }

    #[test]
    fn every_head_header_target_method_and_body_limit_is_enforced() {
        let prefix = b"GET / HTTP/1.1\r\nx: ";
        let suffix = b"\r\n\r\n";
        for bytes in [HEAD_LIMIT - 1, HEAD_LIMIT, HEAD_LIMIT + 1] {
            let request = [
                prefix.as_slice(),
                &vec![b'a'; bytes - prefix.len() - suffix.len()],
                suffix.as_slice(),
            ]
            .concat();
            let result = parse(&request);
            if bytes <= HEAD_LIMIT {
                assert!(result.is_ok(), "head {bytes}");
            } else {
                assert_eq!(result.err().unwrap().name(), "RequestTooLong");
            }
        }
        for count in [HEADERS - 1, HEADERS, HEADERS + 1] {
            let request = format!("GET / HTTP/1.1\r\n{}\r\n", "x: a\r\n".repeat(count));
            let result = parse(request.as_bytes());
            if count <= HEADERS {
                assert_eq!(result.unwrap().headers.len(), count);
            } else {
                assert_eq!(result.err().unwrap().name(), "RequestTooLong");
            }
        }
        for (method, target, valid) in [
            ("A".repeat(16), "/".into(), true),
            ("A".repeat(17), "/".into(), false),
            ("GET".into(), "/".repeat(2048), true),
            ("GET".into(), "/".repeat(2049), false),
        ] {
            let request = format!("{method} {target} HTTP/1.1\r\n\r\n");
            assert_eq!(parse(request.as_bytes()).is_ok(), valid);
        }
        for size in [BODY_LIMIT - 1, BODY_LIMIT, BODY_LIMIT + 1] {
            let mut request =
                format!("POST /prompt HTTP/1.1\r\ncontent-length: {size}\r\n\r\n").into_bytes();
            if size <= BODY_LIMIT {
                request.resize(request.len() + size, b'a');
                assert_eq!(parse(&request).unwrap().body.len(), size);
            } else {
                assert_eq!(refused(&request), "BodyTooLong");
            }
        }
    }

    #[test]
    fn incomplete_requests_are_client_errors_and_all_read_splits_work() {
        let request = b"POST /prompt HTTP/1.1\r\ncontent-length: 6\r\n\r\nabcdef";
        for length in 0..request.len() {
            assert_eq!(
                refused(&request[..length]),
                "InvalidRequest",
                "prefix {length}"
            );
        }
        for split in 0..=request.len() {
            let mut input =
                io::Cursor::new(&request[..split]).chain(io::Cursor::new(&request[split..]));
            let parsed = read(&mut input, &|_| Ok(())).unwrap();
            assert_eq!(parsed.body, b"abcdef", "split {split}");
        }
    }

    #[test]
    fn invalid_framing_never_reaches_the_handler() {
        for fields in [
            "content-length: 0\r\ncontent-length: 5",
            "transfer-encoding: chunked",
            "host : localhost",
        ] {
            let (mut client, accepted) = pair();
            client.set_read_timeout(Some(TIMEOUT)).unwrap();
            client
                .write_all(format!("POST /cancel HTTP/1.1\r\n{fields}\r\n\r\n").as_bytes())
                .unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            let called = Arc::new(AtomicBool::new(false));
            let handled = Arc::clone(&called);
            let result = one(
                accepted.into(),
                &move |_, mut stream| {
                    handled.store(true, Ordering::Relaxed);
                    reply(&mut stream, 200, "text/plain", b"called").unwrap();
                },
                &|_| Ok(()),
            );
            assert!(!called.load(Ordering::Relaxed), "{fields}");
            assert_eq!(result.unwrap_err().name(), "InvalidRequest");
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 400 "), "{response}");
            assert!(
                response.ends_with(r#"{"error":"InvalidRequest"}"#),
                "{response}"
            );
        }
    }

    #[test]
    fn an_accepted_socket_is_blocking_before_the_handler_runs() {
        let (mut client, accepted) = pair();
        // This reproduces the mode macOS inherits from a nonblocking listener.
        accepted.set_nonblocking(true).unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .unwrap();
        one(
            accepted.into(),
            &|_, mut stream| {
                // SAFETY: F_GETFL only inspects the flags of this live socket.
                let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFL) };
                assert_ne!(flags, -1);
                assert_eq!(flags & libc::O_NONBLOCK, 0);
                reply(&mut stream, 200, "text/plain", b"ok").unwrap();
            },
            &|_| Ok(()),
        )
        .unwrap();
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.ends_with("\r\n\r\nok"));
    }
}
