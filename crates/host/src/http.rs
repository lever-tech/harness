//! One exchange at a time: a POST over HTTP/1.1, with no redirects, retries,
//! or compression. A connection whose response ended cleanly waits in the
//! client's pool for the next request to the same origin through the same
//! proxy; one the server closed meanwhile is dropped before any byte of a
//! request is sent. Rustls owns TLS and the system owns name lookup. A
//! response body is an `io::Read` that obeys the idle timeout, the size
//! limit, and cancellation.
mod body;
mod proxy;
mod stream;

use crate::{
    cancel::{self, Flag},
    clock::Clock,
};
use body::{Body, Head, token};
use lh_core::error::{Error, Fact, Result};
use lh_core::url::Url;
use proxy::Proxies;
use rustls::{ClientConfig, RootCertStore, pki_types::CertificateDer, pki_types::pem::PemObject};
use std::{
    ffi::OsString,
    io::{self, BufReader, Read, Write},
    path::Path,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};
use stream::{Idle, Stream};

/// Idle connections one client keeps.
const POOL: usize = 4;
/// The TLS config on the system's roots, one per process: made at the first
/// HTTPS request, as the roots are slow to load and plain HTTP never needs
/// them.
static SYSTEM: OnceLock<Arc<ClientConfig>> = OnceLock::new();

pub struct Client {
    /// The TLS config on the roots `ca` gave; `SYSTEM` when `None`.
    tls: Option<Arc<ClientConfig>>,
    proxies: Proxies,
    /// Times connects and waits for data.
    clock: Clock,
    /// Connections between requests, oldest first.
    pool: Mutex<Vec<(Key, Idle)>>,
}
/// What a connection is good for: the scheme, the origin, and any proxy.
#[derive(Clone, PartialEq, Eq)]
struct Key {
    tls: bool,
    host: String,
    port: u16,
    proxy: Option<(String, u16)>,
}
pub struct Request<'a> {
    pub body: &'a [u8],
    pub headers: &'a [(String, String)],
    pub timeout_ms: u32,
    /// Absolute monotonic end from this client's clock. None preserves the
    /// ordinary idle-only timeout, even while a response keeps making progress.
    pub deadline: Option<Instant>,
    pub response_limit: usize,
    pub content_type: &'a str,
}
impl Default for Request<'_> {
    fn default() -> Self {
        Self {
            body: &[],
            headers: &[],
            timeout_ms: 120_000,
            deadline: None,
            response_limit: 16 * 1024 * 1024,
            content_type: "application/json",
        }
    }
}
/// A request ready to go on an open connection: nothing of it has left yet.
pub struct Unsent<'a> {
    stream: Stream<'a>,
    bytes: Vec<u8>,
    limit: usize,
    client: &'a Client,
    key: Key,
}
pub struct Response<'a> {
    pub status: u16,
    /// Seconds the server asks a client to wait before it tries again.
    pub retry_after: Option<u64>,
    /// The provider's ID for this request, for its support.
    pub request_id: Option<String>,
    /// Private, transient ChatGPT routing state. Never log or persist it.
    pub codex_turn_state: Option<String>,
    /// Whether the body may be an event stream, by its `content-type`.
    pub event_stream: bool,
    /// Body bytes read so far.
    pub bytes: usize,
    body: Body<BufReader<Stream<'a>>>,
    limit: usize,
    /// Where the connection goes back once the body ended cleanly.
    client: &'a Client,
    key: Key,
    keep_alive: bool,
}

impl Client {
    /// Trusts only `ca` when given, else the system's roots. Proxies come
    /// from the environment only with `proxy_env`.
    pub fn new(ca: Option<&Path>, proxy_env: bool, clock: Clock) -> Result<Self> {
        let variables: Vec<_> = std::env::vars_os().collect();
        Self::with_environment(ca, proxy_env, &variables, clock)
    }
    /// Like `new`, but proxy selection uses only the supplied variables.
    pub fn with_environment(
        ca: Option<&Path>,
        proxy_env: bool,
        variables: &[(OsString, OsString)],
        clock: Clock,
    ) -> Result<Self> {
        let proxies = match proxy_env {
            true => Proxies::from_environment(variables)?,
            false => Proxies::default(),
        };
        Self::with(ca, proxies, clock)
    }
    fn with(ca: Option<&Path>, proxies: Proxies, clock: Clock) -> Result<Self> {
        let tls = match ca {
            Some(path) => {
                let mut roots = RootCertStore::empty();
                let bytes = crate::file::read(path, 1024 * 1024)?.into_bytes();
                for cert in CertificateDer::pem_slice_iter(&bytes) {
                    let cert = cert.map_err(|_| Error::new("InvalidCertificate"))?;
                    roots
                        .add(cert)
                        .map_err(|_| Error::new("InvalidCertificate"))?;
                }
                if roots.is_empty() {
                    return Err(Error::new("InvalidCertificate"));
                }
                Some(config(roots)?)
            }
            None => None,
        };
        Ok(Self {
            tls,
            proxies,
            clock,
            pool: Mutex::new(Vec::new()),
        })
    }
    fn tls(&self) -> Result<Arc<ClientConfig>> {
        if let Some(tls) = self.tls.as_ref().or_else(|| SYSTEM.get()) {
            return Ok(tls.clone());
        }
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        // Every certificate would fail as untrusted; name the cause.
        if roots.is_empty() {
            return Err(Error::new("NoSystemRoots"));
        }
        let tls = config(roots)?;
        Ok(SYSTEM.get_or_init(|| tls).clone())
    }
    /// A pooled connection for `key` the server still holds open. Those it
    /// closed are dropped: the request goes on a new one, unsent so far.
    fn reuse(&self, key: &Key) -> Option<Idle> {
        let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(index) = pool.iter().rposition(|(k, _)| k == key) {
            let (_, idle) = pool.remove(index);
            if idle.open() {
                return Some(idle);
            }
        }
        None
    }
    fn park(&self, key: Key, idle: Idle) {
        let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        if pool.len() == POOL {
            pool.remove(0);
        }
        pool.push((key, idle));
    }
    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Sends one POST and waits for the response head. Callers act on the
    /// status; `body` reads only a 200.
    pub fn post<'a>(
        &'a self,
        url: &str,
        options: Request<'_>,
        flag: &'a Flag,
    ) -> Result<Response<'a>> {
        self.connect(url, options, flag)?.send()
    }
    /// A foreground operation can be abandoned without cancelling its run.
    /// Both flags apply to lookup, connect, TLS, headers and every body read.
    pub fn post_cancellable<'a>(
        &'a self,
        url: &str,
        options: Request<'_>,
        flag: &'a Flag,
        operation: &'a Flag,
    ) -> Result<Response<'a>> {
        self.connect_inner(url, options, (flag, Some(operation)))?
            .send()
    }
    /// Connects for one POST, through any proxy and the TLS handshake, and
    /// sends nothing yet: a failure here is one the server never saw.
    pub fn connect<'a>(
        &'a self,
        url: &str,
        options: Request<'_>,
        flag: &'a Flag,
    ) -> Result<Unsent<'a>> {
        self.connect_inner(url, options, (flag, None))
    }
    fn connect_inner<'a>(
        &'a self,
        url: &str,
        options: Request<'_>,
        flags: (&'a Flag, Option<&'a Flag>),
    ) -> Result<Unsent<'a>> {
        cancel::check(flags.0)?;
        if let Some(flag) = flags.1 {
            cancel::check(flag)?;
        }
        if options.deadline.is_some_and(|end| self.clock.now() >= end) {
            return Err(Error::new("RequestTimeout"));
        }
        if options.body.len() > lh_core::wire::BODY_LIMIT || options.timeout_ms == 0 {
            return Err(Error::new("RequestLimit"));
        }
        let url = Url::parse(url)?;
        let idle = Duration::from_millis(options.timeout_ms.into());
        let head = request(&url, &options)?;
        let proxy = self.proxies.get(&url);
        let key = Key {
            tls: url.scheme == "https",
            host: url.host.clone(),
            port: url.port,
            proxy: proxy.map(|proxy| (proxy.host.clone(), proxy.port)),
        };
        let stream = match self.reuse(&key) {
            Some(open) => Stream::resume(open, flags, idle, &self.clock, options.deadline)?,
            None => self.open(&url, proxy, flags, idle, options.deadline)?,
        };
        // Through a proxy, plain HTTP names the whole URL.
        let target = match proxy {
            Some(_) if url.scheme == "http" => {
                format!("http://{}{}", url.authority(), url.target())
            }
            _ => url.target(),
        };
        let mut bytes = format!("POST {target} HTTP/1.1\r\n").into_bytes();
        bytes.extend_from_slice(&head);
        bytes.extend_from_slice(options.body);
        stream.check()?;
        Ok(Unsent {
            stream,
            bytes,
            limit: options.response_limit,
            client: self,
            key,
        })
    }
    /// A new connection to `url`, through `proxy` if any, past the TLS
    /// handshake for HTTPS.
    fn open<'a>(
        &'a self,
        url: &Url,
        proxy: Option<&Url>,
        flags: (&'a Flag, Option<&'a Flag>),
        idle: Duration,
        deadline: Option<Instant>,
    ) -> Result<Stream<'a>> {
        let peer = proxy.unwrap_or(url);
        // Host and port only: a URL's path or query can hold a key.
        let host = |url: &Url| Fact::Detail("host", format!("{}:{}", url.host, url.port));
        // The roots load before connecting: loading system roots can take
        // seconds, long enough for a server to drop an idle connection.
        let tls = match url.scheme == "https" {
            true => Some(self.tls()?),
            false => None,
        };
        let mut stream =
            Stream::connect(peer.name(), peer.port, flags, idle, &self.clock, deadline)
                .map_err(|error| error.with(host(peer)))?;
        if let Some(tls) = tls {
            if proxy.is_some() {
                stream = tunnel(stream, url).map_err(|error| error.with(host(peer)))?;
            }
            let tls = stream.tls(&tls, url.name());
            stream = tls.map_err(|error| error.with(host(url)))?;
        }
        Ok(stream)
    }
}
/// A client TLS config trusting `roots`.
fn config(roots: RootCertStore) -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| Error::new("TransportSetup"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(tls))
}
impl<'a> Unsent<'a> {
    /// Sends the request and waits for the response head.
    pub fn send(mut self) -> Result<Response<'a>> {
        self.stream.write_all(&self.bytes)?;
        self.stream.flush()?;
        let mut reader = BufReader::new(self.stream);
        let head = Head::read(&mut reader)?;
        reader.get_ref().check()?;
        Ok(Response {
            status: head.status,
            retry_after: head.retry_after(),
            request_id: head.request_id(),
            codex_turn_state: head.codex_turn_state(),
            event_stream: head.event_stream(),
            bytes: 0,
            body: Body {
                framing: head.framing()?,
                reader,
            },
            limit: self.limit,
            client: self.client,
            key: self.key,
            keep_alive: head.keep_alive(),
        })
    }
}
/// The header lines after the request line. Names are sent in lowercase.
fn request(url: &Url, options: &Request<'_>) -> Result<Vec<u8>> {
    let mut head = format!(
        "host: {}\r\nuser-agent: lh/{}\r\naccept-encoding: identity\r\ncontent-type: {}\r\ncontent-length: {}\r\n",
        url.authority(),
        env!("CARGO_PKG_VERSION"),
        options.content_type,
        options.body.len(),
    );
    for (name, value) in options
        .headers
        .iter()
        .map(|(n, v)| (n.as_str(), v.as_str()))
    {
        let text = |b: u8| b == b'\t' || (b' '..=b'~').contains(&b);
        if name.is_empty() || !name.bytes().all(token) || !value.bytes().all(text) {
            return Err(Error::new("InvalidHeader"));
        }
        head.push_str(&format!("{}: {value}\r\n", name.to_ascii_lowercase()));
    }
    if !options
        .content_type
        .bytes()
        .all(|b| (b' '..=b'~').contains(&b))
    {
        return Err(Error::new("InvalidHeader"));
    }
    head.push_str("\r\n");
    Ok(head.into_bytes())
}
/// Asks the proxy for a tunnel to the URL's host and port.
fn tunnel<'a>(mut stream: Stream<'a>, url: &Url) -> Result<Stream<'a>> {
    let authority = format!("{}:{}", url.host, url.port);
    stream.write_all(
        format!("CONNECT {authority} HTTP/1.1\r\nhost: {authority}\r\n\r\n").as_bytes(),
    )?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let head = Head::read(&mut reader)?;
    reader.get_ref().check()?;
    // The proxy speaks first only to refuse; TLS must start clean.
    if !(200..300).contains(&head.status) || !reader.buffer().is_empty() {
        return Err(Error::new("ProxyRefused").with(Fact::Status(head.status)));
    }
    Ok(reader.into_inner())
}
impl Response<'_> {
    /// The whole body of a 200 reply; any other status is `HttpStatus`.
    pub fn body(mut self) -> Result<Vec<u8>> {
        if self.status != 200 {
            return Err(Error::new("HttpStatus").with(Fact::Status(self.status)));
        }
        let mut bytes = Vec::new();
        self.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}
impl Drop for Response<'_> {
    /// Pools the connection if its body ended where its framing said and
    /// the server left nothing unread.
    fn drop(&mut self) {
        let clean = self.keep_alive && self.body.done() && self.body.reader.buffer().is_empty();
        if let Some(idle) = clean.then(|| self.body.reader.get_mut().park()).flatten() {
            self.client.park(self.key.clone(), idle);
        }
    }
}
impl Read for Response<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.body.reader.get_ref().check()?;
        let room = self.limit - self.bytes;
        let wanted = buf.len().min(room.saturating_add(1));
        let count = self.body.read(&mut buf[..wanted])?;
        if count > room {
            return Err(Error::new("ResponseLimit").into());
        }
        self.bytes += count;
        self.body.reader.get_ref().check()?;
        Ok(count)
    }
}

/// A synthetic TLS server using a fixture chain from `http/testdata` and the
/// public test key. The caller must explicitly trust that chain; no system
/// trust is changed.
#[cfg(any(test, feature = "testing"))]
pub fn tls_acceptor(certificate: &str) -> Arc<rustls::ServerConfig> {
    let fixtures = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/http/testdata"));
    let key = rustls::pki_types::PrivateKeyDer::from_pem_file(fixtures.join("server.key")).unwrap();
    let certs = CertificateDer::pem_file_iter(fixtures.join(certificate))
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    Arc::new(tls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_testkit::{Peer, read_request, response, until_closed};
    use std::{io::Write, net::TcpListener, sync::atomic::Ordering, thread};

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/http/testdata");

    fn proxied(var: &str, value: &str, ca: Option<&Path>) -> Client {
        let proxies = Proxies::parse(|name| (name == var).then(|| value.to_owned())).unwrap();
        Client::with(ca, proxies, Clock::test(None)).unwrap()
    }
    fn collect(url: &str, request: Request<'_>, flag: &Flag) -> Result<Vec<u8>> {
        client().post(url, request, flag)?.body()
    }
    fn client() -> Client {
        Client::new(None, false, Clock::test(None)).unwrap()
    }
    fn timed(timeout_ms: u32) -> Request<'static> {
        Request {
            timeout_ms,
            ..Request::default()
        }
    }
    /// A listener on `host` and its `http://` URL.
    fn listen(host: &str) -> (TcpListener, String) {
        let listener = TcpListener::bind((host, 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        (listener, url)
    }

    #[test]
    fn an_absolute_deadline_also_bounds_already_buffered_response_bytes() {
        assert!(Request::default().deadline.is_none());
        let peer = Peer::start(vec![response("buffered body")]);
        let clock = Clock::test(None);
        let client = Client::new(None, false, clock.clone()).unwrap();
        let flag = Flag::new(false);
        let request = Request {
            deadline: Some(clock.now() + Duration::from_secs(30)),
            ..Request::default()
        };
        let mut response = client.post(&peer.url, request, &flag).unwrap();
        clock.advance(Duration::from_secs(30));
        let error = response.read(&mut [0]).unwrap_err();
        assert_eq!(Error::from(error).name(), "RequestTimeout");
        peer.finish();
    }

    #[test]
    fn exact_body_headers_no_redirects_truncation_and_response_limit() {
        let redirect = b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let short = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort";
        let full = Request::default().response_limit;
        for (reply, limit, expected) in [
            (response("answer"), full, None),
            (redirect.to_vec(), full, Some("HttpStatus")),
            (short.to_vec(), full, Some("TransportFailed")),
            // The response limit stops the exchange.
            (response("too much"), 2, Some("ResponseLimit")),
        ] {
            let peer = Peer::start(vec![reply]);
            let request = Request {
                body: b"\x00binary\xff",
                headers: &[("authorization".into(), "Bearer synthetic".into())],
                response_limit: limit,
                ..Request::default()
            };
            let result = collect(&peer.url, request, &Flag::new(false));
            match expected {
                Some(error) => assert_eq!(result.unwrap_err().name(), error),
                None => assert_eq!(result.unwrap(), b"answer"),
            }
            let requests = peer.finish();
            assert_eq!(requests[0].body, b"\x00binary\xff");
            assert!(requests[0].head.contains("Bearer synthetic"));
            assert!(requests[0].head.contains("lh/0.0.0"));
        }
    }

    #[test]
    fn chunked_bodies_header_checks_and_no_routing_metadata_from_interim_heads_or_trailers() {
        let peer = Peer::start(vec![b"HTTP/1.1 100 Continue\r\nx-codex-turn-state: private-interim\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\nx-codex-turn-state: private-trailer\r\n\r\n".to_vec()]);
        let (client, flag) = (client(), Flag::new(false));
        let mut response = client.post(&peer.url, Request::default(), &flag).unwrap();
        let mut bytes = Vec::new();
        response.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"hello");
        assert!(response.codex_turn_state.is_none());
        peer.finish();
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        let peer = Peer::start(vec![chunked.to_vec()]);
        let body = collect(&peer.url, Request::default(), &Flag::new(false)).unwrap();
        assert_eq!(body, b"hello");
        let head = &peer.finish()[0].head;
        assert!(
            head.starts_with("POST / HTTP/1.1\r\nhost: 127.0.0.1:"),
            "{head}"
        );
        for header in [("x", "a\r\ninjected: 1"), ("bad name", "v"), ("", "v")] {
            let headers = [(header.0.to_owned(), header.1.to_owned())];
            let request = Request {
                headers: &headers,
                ..Request::default()
            };
            let error = collect("http://127.0.0.1:9/", request, &Flag::new(false)).unwrap_err();
            assert_eq!(error.name(), "InvalidHeader");
        }
    }

    #[test]
    fn plain_http_through_a_proxy_names_the_whole_url_and_disabled_proxies_ignore_it() {
        let proxy = Peer::start(vec![response("via proxy")]);
        let (client, flag) = (proxied("http_proxy", &proxy.url, None), Flag::new(false));
        let reply = client.post("http://origin.invalid:81/x?y", Request::default(), &flag);
        assert_eq!(reply.unwrap().body().unwrap(), b"via proxy");
        let head = &proxy.finish()[0].head;
        let line = "POST http://origin.invalid:81/x?y HTTP/1.1\r\n";
        assert!(head.starts_with(line), "{head}");
        assert!(head.contains("host: origin.invalid:81\r\n"));
        // An explicit environment selects the proxy.
        let proxy = Peer::start(vec![response("submitting proxy")]);
        let variables = vec![("http_proxy".into(), proxy.url.clone().into())];
        let client = Client::with_environment(None, true, &variables, Clock::test(None)).unwrap();
        let reply = client.post("http://origin.invalid/model", Request::default(), &flag);
        assert_eq!(reply.unwrap().body().unwrap(), b"submitting proxy");
        let head = &proxy.finish()[0].head;
        assert!(
            head.starts_with("POST http://origin.invalid/model HTTP/1.1\r\n"),
            "{head}"
        );

        let invalid = vec![("http_proxy".into(), "socks5://not-supported".into())];
        let error = Client::with_environment(None, true, &invalid, Clock::test(None));
        assert_eq!(error.err().unwrap().name(), "InvalidProxy");
        let direct = Client::with_environment(None, false, &invalid, Clock::test(None)).unwrap();
        let url = Url::parse("http://origin.invalid/").unwrap();
        assert!(direct.proxies.get(&url).is_none());
        let empty = Client::with_environment(None, true, &[], Clock::test(None)).unwrap();
        assert!(empty.proxies.get(&url).is_none());
    }

    #[test]
    fn https_through_a_proxy_tunnels_and_checks_the_origin() {
        for refuse in [false, true] {
            let (listener, url) = listen("127.0.0.1");
            let tls = super::tls_acceptor("server.pem");
            let proxy = thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let head = read_request(&mut socket).head;
                if refuse {
                    socket
                        .write_all(b"HTTP/1.1 407 Proxy Auth\r\n\r\n")
                        .unwrap();
                    return head;
                }
                socket
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .unwrap();
                let connection = rustls::ServerConnection::new(tls.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(connection, socket);
                let request = read_request(&mut stream).head;
                assert!(request.starts_with("POST /v1 HTTP/1.1\r\nhost: localhost:8443\r\n"));
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecret")
                    .unwrap();
                head
            });
            let ca = Path::new(FIXTURES).join("ca.pem");
            let client = proxied("https_proxy", &url, Some(&ca));
            let flag = Flag::new(false);
            let result = (client.post("https://localhost:8443/v1", Request::default(), &flag))
                .and_then(|response| response.body());
            let head = proxy.join().unwrap();
            assert!(
                head.starts_with("CONNECT localhost:8443 HTTP/1.1\r\n"),
                "{head}"
            );
            match refuse {
                true => assert_eq!(result.unwrap_err().name(), "ProxyRefused"),
                false => assert_eq!(result.unwrap(), b"secret"),
            }
        }
    }
    const KEPT: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";

    #[test]
    fn ten_requests_share_one_kept_connection() {
        let (listener, url) = listen("127.0.0.1");
        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            for _ in 0..10 {
                read_request(&mut socket);
                socket.write_all(KEPT).unwrap();
            }
            listener.set_nonblocking(true).unwrap();
            let again = listener.accept().err().map(|error| error.kind());
            assert_eq!(
                again,
                Some(io::ErrorKind::WouldBlock),
                "a second connection"
            );
        });
        let (client, flag) = (client(), Flag::new(false));
        for _ in 0..10 {
            let response = client.post(&url, timed(3000), &flag).unwrap();
            assert_eq!(response.body().unwrap(), b"ok");
        }
        server.join().unwrap();
    }

    #[test]
    fn a_connection_the_server_closed_is_replaced_before_any_byte_is_sent() {
        let (listener, url) = listen("127.0.0.1");
        let (closed, wait) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            first.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            read_request(&mut first);
            first.write_all(KEPT).unwrap();
            first.shutdown(std::net::Shutdown::Write).unwrap();
            closed.send(()).unwrap();
            let (mut second, _) = listener.accept().unwrap();
            second.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            let request = read_request(&mut second);
            second.write_all(KEPT).unwrap();
            // The client dropped the closed connection without writing.
            let mut late = Vec::new();
            first.read_to_end(&mut late).unwrap();
            listener.set_nonblocking(true).unwrap();
            let again = listener.accept().err().map(|error| error.kind());
            (request.body, late, again)
        });
        let (client, flag) = (client(), Flag::new(false));
        let post = |body: &'static [u8]| {
            let request = Request {
                body,
                ..timed(3000)
            };
            client.post(&url, request, &flag).unwrap().body().unwrap()
        };
        assert_eq!(post(b"one"), b"ok");
        wait.recv().unwrap();
        // The server's end of stream reaches the pooled connection.
        let pool = client.pool.lock().unwrap();
        assert!(pool.len() == 1 && pool[0].1.wait_closed());
        drop(pool);
        assert_eq!(post(b"two"), b"ok");
        drop(client);
        let (body, late, again) = server.join().unwrap();
        assert_eq!(body, b"two");
        assert!(late.is_empty(), "bytes on the closed connection");
        assert_eq!(again, Some(io::ErrorKind::WouldBlock), "a third connection");
    }

    #[test]
    fn pending_request_obeys_cancellation_and_deadline() {
        for cancelled in [false, true] {
            let (listener, url) = listen("127.0.0.1");
            let flag = Flag::new(false);
            let clock = Clock::test(None);
            let client = Client::new(None, false, clock.clone()).unwrap();
            thread::scope(|scope| {
                let flag = &flag;
                scope.spawn(move || {
                    // The request arrives; no reply ever does.
                    let (mut stream, _) = listener.accept().unwrap();
                    read_request(&mut stream);
                    until_closed(&mut stream, || match cancelled {
                        true => flag.store(true, Ordering::Relaxed),
                        false => clock.advance(Duration::from_millis(500)),
                    });
                });
                let error = client.post(&url, timed(1000), flag).err().unwrap();
                let expected = if cancelled {
                    "Cancelled"
                } else {
                    "RequestTimeout"
                };
                assert_eq!(error.name(), expected);
            });
        }
    }

    #[test]
    fn tls_peer_checks_root_and_hostname() {
        for mode in ["trusted", "untrusted", "wrong-host"] {
            let host = if mode == "wrong-host" {
                "127.0.0.1"
            } else {
                "localhost"
            };
            // Listen where the client connects first: `localhost` may be
            // `::1`, whose port another program can hold.
            let listener = TcpListener::bind((host, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let tls = super::tls_acceptor("server.pem");
            let peer = thread::spawn(move || {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let connection = rustls::ServerConnection::new(tls.clone()).unwrap();
                let mut stream = rustls::StreamOwned::new(connection, socket);
                if stream.conn.complete_io(&mut stream.sock).is_err() {
                    return false;
                }
                let mut request = Vec::new();
                let mut byte = [0];
                while !request.ends_with(b"\r\n\r\n") {
                    if request.len() == 16384 || stream.read_exact(&mut byte).is_err() {
                        return false;
                    }
                    request.push(byte[0]);
                }
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nfixture",
                    )
                    .unwrap();
                true
            });
            let ca = Path::new(FIXTURES).join("ca.pem");
            let mut client = Client::new(Some(&ca), false, Clock::test(None)).unwrap();
            if mode == "untrusted" {
                // An explicit empty trust store tests certificate rejection,
                // independently of the host keychain or Nix build sandbox.
                client.tls = Some(config(RootCertStore::empty()).unwrap());
            }
            let flag = Flag::new(false);
            let result = (client.post(&format!("https://{host}:{port}/"), timed(3000), &flag))
                .and_then(|response| response.body());
            let expected = match mode {
                "trusted" => Ok(b"fixture".to_vec()),
                _ => Err(Error::new("UntrustedCertificate")),
            };
            assert_eq!(result, expected, "{mode}");
            // The fixture says `connection: close`; a failed handshake parks nothing.
            assert!(client.pool.lock().unwrap().is_empty());
            let reached = peer.join().unwrap();
            assert_eq!(
                reached,
                mode == "trusted",
                "HTTP bytes must not reach an untrusted peer"
            );
        }
    }
}
