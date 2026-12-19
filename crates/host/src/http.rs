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
    VERSION,
    cancel::{self, Flag},
    clock::Clock,
};
pub(crate) use body::LINE_LIMIT;
use body::{Body, Head, token};
use lh_core::error::{Error, Fact, Result};
use lh_core::url::{Scheme, Url};
use proxy::Proxies;
use rustls::{ClientConfig, RootCertStore, pki_types::CertificateDer, pki_types::pem::PemObject};
use std::{
    ffi::OsString,
    io::{self, BufReader, Read, Write},
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};
use stream::{CONNECT, Idle, Stream};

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
    /// The address the last `POOL` keys connected to, oldest first.
    peers: Mutex<Vec<(Key, SocketAddr)>>,
}
/// What a connection is good for: the scheme, the origin, and any proxy.
#[derive(Clone, PartialEq, Eq, Hash)]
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
            timeout_ms: 60_000,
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
    reused: bool,
}
pub struct Response<'a> {
    pub status: u16,
    pub bytes: usize,
    headers: Vec<(String, Vec<u8>)>,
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
    pub(crate) fn with_environment(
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
            peers: Mutex::default(),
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
            if idle.open(&self.clock) {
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
    /// Drops all idle keep-alive connections held in the pool.
    pub fn clear_pool(&self) {
        self.pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// The address the last new connection for `url` went to: the
    /// provider's, or its proxy's.
    pub fn peer(&self, url: &str) -> Option<SocketAddr> {
        let url = Url::parse(url).ok()?;
        let key = Key::of(&url, self.proxies.get(&url));
        let peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);

        peers.iter().find(|(k, _)| *k == key).map(|(_, peer)| *peer)
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Sends one POST and waits for the response head. Callers act on the
    /// status; `body` reads only a 200.
    ///
    /// It goes once: a server that took it may have done its work, and no
    /// failure after it left says which. A request whose repeat does no
    /// more than cost again is [`Client::post_repeatable`]'s.
    pub fn post<'a>(
        &'a self,
        url: &str,
        options: Request<'_>,
        flag: &'a Flag,
    ) -> Result<Response<'a>> {
        self.connect(url, options, flag)?.send()
    }
    /// As [`Client::post`], for a request that may go twice, as one for a
    /// completion may: sent again, it is answered again and nothing else is
    /// different. A reused connection that failed it is tried once more on a
    /// new one.
    pub fn post_repeatable<'a>(
        &'a self,
        url: &str,
        options: Request<'_>,
        flag: &'a Flag,
    ) -> Result<Response<'a>> {
        self.exchange("POST", url, &options, (flag, None))
    }
    /// Connects for one POST, through any proxy and the TLS handshake, and
    /// sends nothing yet: a failure here is one the server never saw.
    pub fn connect<'a>(
        &'a self,
        url: &str,
        options: Request<'_>,
        flag: &'a Flag,
    ) -> Result<Unsent<'a>> {
        self.connect_inner("POST", url, &options, (flag, None), true)
    }
    pub fn get<'a>(
        &'a self,
        url: &str,
        options: Request<'_>,
        flag: &'a Flag,
    ) -> Result<Response<'a>> {
        self.exchange("GET", url, &options, (flag, None))
    }

    /// Sends one exchange that may go twice, recovering once on a fresh
    /// connection if a reused keep-alive socket was closed by the peer between
    /// pool check and response head (RFC 9112 §9.8). Whether the peer read the
    /// request first is not known here, so only a request a repeat cannot
    /// harm comes this way (RFC 9110 §9.2.2).
    fn exchange<'a>(
        &'a self,
        method: &str,
        url: &str,
        options: &Request<'_>,
        flags: (&'a Flag, Option<&'a Flag>),
    ) -> Result<Response<'a>> {
        let unsent = self.connect_inner(method, url, options, flags, true)?;
        let reused = unsent.reused;
        match unsent.send() {
            Ok(response) => Ok(response),
            Err(error) if reused && error.name() == Error::TRANSPORT_FAILED => self
                .connect_inner(method, url, options, flags, false)?
                .send(),
            Err(error) => Err(error),
        }
    }

    fn connect_inner<'a>(
        &'a self,
        method: &str,
        url: &str,
        options: &Request<'_>,
        flags: (&'a Flag, Option<&'a Flag>),
        reuse: bool,
    ) -> Result<Unsent<'a>> {
        cancel::check(flags.0)?;
        if let Some(flag) = flags.1 {
            cancel::check(flag)?;
        }
        if options.deadline.is_some_and(|end| self.clock.now() >= end) {
            return Err(Error::new("RequestTimeout"));
        }
        if options.body.len() > lh_wire::BODY_LIMIT || options.timeout_ms == 0 {
            return Err(Error::new("RequestLimit"));
        }
        let url = Url::parse(url)?;
        let idle = Duration::from_millis(options.timeout_ms.into());
        let head = request(&url, options)?;
        let proxy = self.proxies.get(&url);
        let key = Key::of(&url, proxy);
        let (stream, reused) = match reuse.then(|| self.reuse(&key)).flatten() {
            Some(open) => (
                Stream::resume(open, flags, idle, &self.clock, options.deadline)?,
                true,
            ),
            None => (
                self.open(&url, proxy, flags, idle, options.deadline)?,
                false,
            ),
        };
        // Through a proxy, plain HTTP names the whole URL.
        let target = match proxy {
            Some(_) if url.scheme() == Scheme::Http => {
                format!("http://{}{}", url.authority(), url.target())
            }
            _ => url.target(),
        };
        let mut bytes = format!("{method} {target} HTTP/1.1\r\n").into_bytes();
        bytes.extend_from_slice(&head);
        bytes.extend_from_slice(options.body);
        stream.check()?;
        Ok(Unsent {
            stream,
            bytes,
            limit: options.response_limit,
            client: self,
            key,
            reused,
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
        let host = |url: &Url| Fact::Detail("host", format!("{}:{}", url.host(), url.port()));
        // The roots load before connecting: loading system roots can take
        // seconds, long enough for a server to drop an idle connection.
        let tls = match url.scheme() == Scheme::Https {
            true => Some(self.tls()?),
            false => None,
        };
        let bound = self.clock.now() + CONNECT.min(idle);
        let open_end = deadline.map_or(bound, |end| end.min(bound));
        let addresses = stream::resolve(
            peer.name(),
            peer.port(),
            flags,
            &self.clock,
            open_end,
            deadline,
        )
        .map_err(|error| error.with(host(peer)))?;
        self.open_addresses(
            &addresses,
            url,
            proxy,
            tls.as_ref(),
            flags,
            idle,
            open_end,
            deadline,
        )
    }

    /// Tries each resolved address with an equal share of the remaining open
    /// budget for TCP connect, proxy tunnel, and TLS handshake, so an address
    /// that drops packets (often IPv6) cannot stall the request past its share.
    #[allow(clippy::too_many_arguments)]
    fn open_addresses<'a>(
        &'a self,
        addresses: &[SocketAddr],
        url: &Url,
        proxy: Option<&Url>,
        tls: Option<&Arc<ClientConfig>>,
        flags: (&'a Flag, Option<&'a Flag>),
        idle: Duration,
        open_end: Instant,
        deadline: Option<Instant>,
    ) -> Result<Stream<'a>> {
        let peer = proxy.unwrap_or(url);
        let host = |url: &Url| Fact::Detail("host", format!("{}:{}", url.host(), url.port()));
        let caller_ok = || {
            cancel::check(flags.0)?;
            if let Some(flag) = flags.1 {
                cancel::check(flag)?;
            }
            if deadline.is_some_and(|end| self.clock.now() >= end) {
                return Err(Error::new("RequestTimeout"));
            }
            Ok(())
        };

        let mut last = None;
        for (index, address) in addresses.iter().enumerate() {
            caller_ok().map_err(|error| error.with(host(peer)))?;
            let left = open_end.saturating_duration_since(self.clock.now());
            if left.is_zero() {
                return Err(Error::new("RequestTimeout").with(host(peer)));
            }
            let share = (left / (addresses.len() - index) as u32).max(Duration::from_nanos(1));
            let attempt_end = self.clock.now() + share;
            let more = index + 1 < addresses.len();

            let mut stream = match Stream::connect_address(
                *address,
                flags,
                idle,
                &self.clock,
                attempt_end,
                Some(attempt_end),
            ) {
                Ok(stream) => stream,
                Err(error)
                    if more
                        && matches!(error.name(), "ConnectFailed" | "RequestTimeout")
                        && caller_ok().is_ok() =>
                {
                    last = Some(error.with(host(peer)));
                    continue;
                }
                Err(error) => return Err(error.with(host(peer))),
            };

            if let Some(tls) = tls {
                if proxy.is_some() {
                    stream = match tunnel(stream, url) {
                        Ok(stream) => stream,
                        Err(error)
                            if more
                                && matches!(error.name(), "RequestTimeout" | "TransportFailed")
                                && caller_ok().is_ok() =>
                        {
                            last = Some(error.with(host(peer)));
                            continue;
                        }
                        Err(error) => return Err(error.with(host(peer))),
                    };
                }
                stream = match stream.tls(tls, url.name()) {
                    Ok(stream) => stream,
                    Err(error)
                        if more
                            && matches!(error.name(), "RequestTimeout" | "TransportFailed")
                            && caller_ok().is_ok() =>
                    {
                        last = Some(error.with(host(url)));
                        continue;
                    }
                    Err(error) => return Err(error.with(host(url))),
                };
            }

            // Handshake succeeded: restore the caller's request deadline.
            stream
                .set_deadline(deadline)
                .map_err(|error| error.with(host(url)))?;
            let key = Key::of(url, proxy);
            let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
            peers.retain(|(k, _)| *k != key);
            if peers.len() == POOL {
                peers.remove(0);
            }
            peers.push((key, *address));
            return Ok(stream);
        }

        Err(last.unwrap_or_else(|| Error::new("ConnectFailed").with(host(peer))))
    }
}
impl Key {
    fn of(url: &Url, proxy: Option<&Url>) -> Self {
        Self {
            tls: url.scheme() == Scheme::Https,
            host: url.host().to_owned(),
            port: url.port(),
            proxy: proxy.map(|proxy| (proxy.host().to_owned(), proxy.port())),
        }
    }
}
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
    pub fn send(mut self) -> Result<Response<'a>> {
        self.stream.write_all(&self.bytes)?;
        self.stream.flush()?;
        let mut reader = BufReader::new(self.stream);
        let head = Head::read(&mut reader)?;
        reader.get_ref().check()?;
        let framing = head.framing()?;
        let keep_alive = head.keep_alive();
        Ok(Response {
            status: head.status,
            bytes: 0,
            headers: head.headers,
            body: Body { framing, reader },
            limit: self.limit,
            client: self.client,
            key: self.key,
            keep_alive,
        })
    }
}
/// The header lines after the request line. Names are sent in lowercase.
fn request(url: &Url, options: &Request<'_>) -> Result<Vec<u8>> {
    let mut head = format!(
        "host: {}\r\nuser-agent: lh/{}\r\naccept-encoding: identity\r\ncontent-type: {}\r\ncontent-length: {}\r\n",
        url.authority(),
        VERSION,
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
fn tunnel<'a>(mut stream: Stream<'a>, url: &Url) -> Result<Stream<'a>> {
    let authority = format!("{}:{}", url.host(), url.port());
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
fn headers_iter<'a, 'b>(
    headers: &'a [(String, Vec<u8>)],
    name: &'b str,
) -> impl Iterator<Item = &'a [u8]> + use<'a, 'b> {
    headers
        .iter()
        .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_slice())
}

/// Response header lookup, ASCII case-insensitive, in wire order.
pub(crate) trait Headers {
    fn raw_headers(&self) -> &[(String, Vec<u8>)];

    fn header(&self, name: &str) -> Option<&[u8]> {
        headers_iter(self.raw_headers(), name).next()
    }

    fn headers<'a, 'b>(
        &'a self,
        name: &'b str,
    ) -> impl Iterator<Item = &'a [u8]> + use<'a, 'b, Self> {
        headers_iter(self.raw_headers(), name)
    }
}

impl Headers for Response<'_> {
    fn raw_headers(&self) -> &[(String, Vec<u8>)] {
        &self.headers
    }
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
#[cfg(test)]
pub(crate) fn tls_acceptor(certificate: &str) -> Arc<rustls::ServerConfig> {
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
pub(crate) struct Fixture<R> {
    pub status: u16,
    headers: Vec<(String, Vec<u8>)>,
    body: Body<R>,
}

#[cfg(test)]
impl<R> Headers for Fixture<R> {
    fn raw_headers(&self) -> &[(String, Vec<u8>)] {
        &self.headers
    }
}

#[cfg(test)]
impl<R: std::io::BufRead> Read for Fixture<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.body.read(buf)
    }
}

#[cfg(test)]
pub(crate) fn fixture<R: std::io::BufRead>(mut reader: R) -> Result<Fixture<R>> {
    let head = Head::read(&mut reader)?;
    let framing = head.framing()?;
    Ok(Fixture {
        status: head.status,
        headers: head.headers,
        body: Body { framing, reader },
    })
}

#[cfg(test)]
#[path = "http/tests.rs"]
mod tests;
