//! One exchange at a time: a POST over HTTP/1.1 on its own connection, with
//! no redirects, retries, or compression. Rustls owns TLS and the system owns
//! name lookup. A response body is an `io::Read` that obeys the idle timeout,
//! the size limit, and cancellation.
mod body;
mod proxy;
mod stream;
mod url;

pub use url::{Url, form};

use crate::{
    cancel::{self, Flag},
    error::{Error, Result},
};
use body::{Body, Head};
use proxy::Proxies;
use rustls::{ClientConfig, RootCertStore, pki_types::CertificateDer, pki_types::pem::PemObject};
use std::{
    io::{self, BufReader, Read, Write},
    path::Path,
    sync::Arc,
    time::Duration,
};
use stream::Stream;

pub struct Client {
    tls: Arc<ClientConfig>,
    proxies: Proxies,
}
pub struct Request<'a> {
    pub body: Vec<u8>,
    pub headers: &'a [(String, String)],
    pub timeout_ms: u32,
    pub response_limit: usize,
    pub content_type: &'a str,
}
impl Default for Request<'_> {
    fn default() -> Self {
        Self {
            body: Vec::new(),
            headers: &[],
            timeout_ms: 120_000,
            response_limit: 16 * 1024 * 1024,
            content_type: "application/json",
        }
    }
}
pub struct Response<'a> {
    pub status: u16,
    /// Body bytes read so far.
    pub bytes: usize,
    body: Body<BufReader<Stream<'a>>>,
    limit: usize,
}

impl Client {
    /// Trusts only `ca` when given, else the system's roots. Proxies come
    /// from the environment only with `proxy_env`.
    pub fn new(ca: Option<&Path>, proxy_env: bool) -> Result<Self> {
        let proxies = match proxy_env {
            true => Proxies::from_env()?,
            false => Proxies::default(),
        };
        Self::with(ca, proxies)
    }
    fn with(ca: Option<&Path>, proxies: Proxies) -> Result<Self> {
        let mut roots = RootCertStore::empty();
        match ca {
            Some(path) => {
                let bytes = crate::file::read(path, 1024 * 1024)?;
                for cert in CertificateDer::pem_slice_iter(&bytes) {
                    let cert = cert.map_err(|_| Error::new("InvalidCertificate"))?;
                    roots
                        .add(cert)
                        .map_err(|_| Error::new("InvalidCertificate"))?;
                }
                if roots.is_empty() {
                    return Err(Error::new("InvalidCertificate"));
                }
            }
            None => {
                roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
            }
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| Error::new("TransportSetup"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            tls: Arc::new(tls),
            proxies,
        })
    }

    /// Sends one POST and waits for the response head. Callers act on the
    /// status; error bodies are never read.
    pub fn post<'a>(
        &'a self,
        url: &str,
        options: Request<'_>,
        flag: &'a Flag,
    ) -> Result<Response<'a>> {
        cancel::check(flag)?;
        if options.body.len() > 4 * 1024 * 1024 || options.timeout_ms == 0 {
            return Err(Error::new("RequestLimit"));
        }
        let url = Url::parse(url)?;
        if !matches!(url.scheme.as_str(), "http" | "https") {
            return Err(Error::new("InvalidEndpoint"));
        }
        let idle = Duration::from_millis(options.timeout_ms.into());
        let head = request(&url, &options)?;
        let proxy = self.proxies.get(&url);
        let port = url.port().unwrap_or_default();
        let mut stream = match proxy {
            Some(proxy) => Stream::connect(&proxy.host, proxy.port().unwrap_or(80), flag, idle)?,
            None => Stream::connect(&url.host, port, flag, idle)?,
        };
        if url.scheme == "https" {
            if proxy.is_some() {
                stream = tunnel(stream, &url)?;
            }
            stream = stream.tls(&self.tls, &url.host)?;
        }
        // Through a proxy, plain HTTP names the whole URL.
        let target = match proxy {
            Some(_) if url.scheme == "http" => {
                format!("http://{}{}", url.authority(), url.target())
            }
            _ => url.target(),
        };
        stream.write_all(format!("POST {target} HTTP/1.1\r\n").as_bytes())?;
        stream.write_all(&head)?;
        stream.write_all(&options.body)?;
        stream.flush()?;
        let mut reader = BufReader::new(stream);
        let head = Head::read(&mut reader)?;
        Ok(Response {
            status: head.status,
            bytes: 0,
            body: Body {
                framing: head.framing()?,
                reader,
            },
            limit: options.response_limit,
        })
    }
}
/// The header lines after the request line. Names are sent in lowercase.
fn request(url: &Url, options: &Request<'_>) -> Result<Vec<u8>> {
    let mut head = format!(
        "host: {}\r\nuser-agent: harness/{}\r\naccept-encoding: identity\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n",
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
        let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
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
    let authority = format!("{}:{}", url.host, url.port().unwrap_or(443));
    stream.write_all(
        format!("CONNECT {authority} HTTP/1.1\r\nhost: {authority}\r\n\r\n").as_bytes(),
    )?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let head = Head::read(&mut reader)?;
    // The proxy speaks first only to refuse; TLS must start clean.
    if !(200..300).contains(&head.status) || !reader.buffer().is_empty() {
        return Err(Error::new("ProxyRefused"));
    }
    Ok(reader.into_inner())
}
impl Response<'_> {
    /// The whole body of a 200 reply; any other status is `HttpStatus`.
    pub fn body(mut self) -> Result<Vec<u8>> {
        if self.status != 200 {
            return Err(Error::new("HttpStatus"));
        }
        let mut bytes = Vec::new();
        self.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
}
impl Read for Response<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let room = self.limit - self.bytes;
        let wanted = buf.len().min(room.saturating_add(1));
        let count = self.body.read(&mut buf[..wanted])?;
        if count > room {
            return Err(Error::new("ResponseLimit").into());
        }
        self.bytes += count;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Peer, read_request, response};
    use rustls::pki_types::pem::PemObject;
    use std::{io::Write, net::TcpListener, sync::atomic::Ordering, thread, time::Instant};

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/http/testdata");

    /// A TLS server for `localhost`, signed by the fixture root.
    fn acceptor() -> Arc<rustls::ServerConfig> {
        let key =
            rustls::pki_types::PrivateKeyDer::from_pem_file(Path::new(FIXTURES).join("server.key"))
                .unwrap();
        let certs = rustls::pki_types::CertificateDer::pem_file_iter(
            Path::new(FIXTURES).join("server.pem"),
        )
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
    fn proxied(var: &str, value: &str, ca: Option<&Path>) -> Client {
        let proxies = Proxies::parse(|name| (name == var).then(|| value.to_owned())).unwrap();
        Client::with(ca, proxies).unwrap()
    }
    fn collect(url: &str, request: Request<'_>, flag: &Flag) -> Result<Vec<u8>> {
        let client = Client::new(None, false).unwrap();
        client.post(url, request, flag)?.body()
    }

    #[test]
    fn exact_body_headers_no_redirects_and_truncation() {
        let redirect = b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let short = b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort";
        for (reply, expected) in [
            (response("answer"), None),
            (redirect.to_vec(), Some("HttpStatus")),
            (short.to_vec(), Some("TransportFailed")),
        ] {
            let peer = Peer::start(vec![reply]);
            let request = Request {
                body: b"\x00binary\xff".to_vec(),
                headers: &[("authorization".into(), "Bearer synthetic".into())],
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
            assert!(requests[0].head.contains("harness/0.0.0"));
        }
    }

    #[test]
    fn chunked_bodies_and_header_checks() {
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
    fn plain_http_through_a_proxy_names_the_whole_url() {
        let proxy = Peer::start(vec![response("via proxy")]);
        let client = proxied("http_proxy", &proxy.url, None);
        let flag = Flag::new(false);
        let response = client.post("http://origin.invalid:81/x?y", Request::default(), &flag);
        assert_eq!(response.unwrap().body().unwrap(), b"via proxy");
        let head = &proxy.finish()[0].head;
        assert!(
            head.starts_with("POST http://origin.invalid:81/x?y HTTP/1.1\r\n"),
            "{head}"
        );
        assert!(head.contains("host: origin.invalid:81\r\n"));
    }

    #[test]
    fn https_through_a_proxy_tunnels_and_checks_the_origin() {
        for refuse in [false, true] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let tls = acceptor();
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
                let request = read_request_tls(&mut stream);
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
    fn read_request_tls(stream: &mut impl Read) -> String {
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        String::from_utf8(request).unwrap()
    }

    #[test]
    fn response_limit_stops_exchange() {
        let peer = Peer::start(vec![response("too much")]);
        let request = Request {
            response_limit: 2,
            ..Request::default()
        };
        let error = collect(&peer.url, request, &Flag::new(false)).unwrap_err();
        assert_eq!(error.name(), "ResponseLimit");
        peer.finish();
    }

    #[test]
    fn pending_request_obeys_cancellation_and_deadline() {
        for cancelled in [false, true] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let flag = Flag::new(false);
            let start = Instant::now();
            thread::scope(|scope| {
                let flag = &flag;
                scope.spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(2)))
                        .unwrap();
                    read_request(&mut stream);
                    if cancelled {
                        flag.store(true, Ordering::Relaxed);
                    }
                    thread::sleep(Duration::from_millis(100));
                });
                let request = Request {
                    timeout_ms: if cancelled { 1000 } else { 30 },
                    ..Request::default()
                };
                let error = collect(&url, request, flag).unwrap_err();
                let expected = if cancelled {
                    "Cancelled"
                } else {
                    "RequestTimeout"
                };
                assert_eq!(error.name(), expected);
            });
            assert!(start.elapsed() < Duration::from_secs(2));
        }
    }

    #[test]
    fn tls_peer_checks_root_and_hostname() {
        for mode in ["trusted", "untrusted", "wrong-host"] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let tls = acceptor();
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
            let client =
                Client::new(if mode == "untrusted" { None } else { Some(&ca) }, false).unwrap();
            let host = if mode == "wrong-host" {
                "127.0.0.1"
            } else {
                "localhost"
            };
            let request = Request {
                timeout_ms: 3000,
                ..Request::default()
            };
            let flag = Flag::new(false);
            let result = (client.post(&format!("https://{host}:{port}/"), request, &flag))
                .and_then(|response| response.body());
            assert_eq!(result.is_ok(), mode == "trusted", "{mode}");
            assert_eq!(
                peer.join().unwrap(),
                mode == "trusted",
                "HTTP bytes must not reach an untrusted peer"
            );
        }
    }
}
