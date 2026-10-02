//! One exchange at a time. Libraries own DNS/TLS/HTTP; callers own semantics.
//! A response body is an `io::Read` that obeys the idle timeout, the size
//! limit, and cancellation.
use crate::{
    cancel::{self, Flag},
    error::{Error, Result},
};
use reqwest::{
    header::{HeaderName, HeaderValue},
    redirect::Policy,
};
use std::{
    io::{self, Cursor, Read},
    path::Path,
    time::Duration,
};

pub struct Client {
    client: reqwest::Client,
    runtime: tokio::runtime::Runtime,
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
    body: reqwest::Response,
    chunk: Cursor<Vec<u8>>,
    runtime: &'a tokio::runtime::Runtime,
    flag: &'a Flag,
    idle: Duration,
    limit: usize,
}

impl Client {
    pub fn new(ca: Option<&Path>, proxy_env: bool) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .http1_only()
            .pool_max_idle_per_host(0)
            .user_agent(concat!("harness/", env!("CARGO_PKG_VERSION")));
        if !proxy_env {
            builder = builder.no_proxy();
        }
        if let Some(path) = ca {
            let bytes = crate::file::read(path, 1024 * 1024)?;
            let roots = reqwest::Certificate::from_pem_bundle(&bytes)
                .map_err(|_| Error::new("InvalidCertificate"))?;
            if roots.is_empty() {
                return Err(Error::new("InvalidCertificate"));
            }
            builder = builder.tls_built_in_root_certs(false);
            for root in roots {
                builder = builder.add_root_certificate(root);
            }
        }
        let client = builder.build().map_err(|_| Error::new("TransportSetup"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self { client, runtime })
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
        let idle = Duration::from_millis(options.timeout_ms.into());
        let limit = options.response_limit;
        let request = self.request(url, options)?;
        let body = wait(&self.runtime, flag, within(idle, request.send()))?;
        Ok(Response {
            status: body.status().as_u16(),
            bytes: 0,
            body,
            chunk: Cursor::default(),
            runtime: &self.runtime,
            flag,
            idle,
            limit,
        })
    }
    fn request(&self, url: &str, options: Request<'_>) -> Result<reqwest::RequestBuilder> {
        if options.body.len() > 4 * 1024 * 1024 || options.timeout_ms == 0 {
            return Err(Error::new("RequestLimit"));
        }
        let url = url::Url::parse(url).map_err(|_| Error::new("InvalidEndpoint"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(Error::new("InvalidEndpoint"));
        }
        let mut request = self
            .client
            .post(url)
            .body(options.body)
            .header("accept-encoding", "identity")
            .header("content-type", options.content_type);
        for (name, value) in options.headers {
            let name =
                HeaderName::from_bytes(name.as_bytes()).map_err(|_| Error::new("InvalidHeader"))?;
            let mut value =
                HeaderValue::from_str(value).map_err(|_| Error::new("InvalidHeader"))?;
            value.set_sensitive(true);
            request = request.header(name, value);
        }
        Ok(request)
    }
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
        loop {
            let count = self.chunk.read(buf)?;
            if count > 0 || buf.is_empty() {
                return Ok(count);
            }
            let next = within(self.idle, self.body.chunk());
            let Some(chunk) = wait(self.runtime, self.flag, next)? else {
                return Ok(0);
            };
            if chunk.len() > self.limit - self.bytes {
                return Err(Error::new("ResponseLimit").into());
            }
            self.bytes += chunk.len();
            self.chunk = Cursor::new(Vec::from(chunk));
        }
    }
}
/// Runs `future` unless the flag is set first.
fn wait<T>(
    runtime: &tokio::runtime::Runtime,
    flag: &Flag,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    cancel::check(flag)?;
    runtime.block_on(async {
        tokio::select! {
            result = future => result,
            _ = wait_cancel(flag) => Err(Error::new("Cancelled")),
        }
    })
}
/// The timeout counts silence, not total time: a long, steady stream is
/// healthy. Each wait for headers or the next chunk gets the full budget.
async fn within<T>(idle: Duration, future: impl Future<Output = reqwest::Result<T>>) -> Result<T> {
    let result = tokio::time::timeout(idle, future).await;
    result
        .map_err(|_| Error::new("RequestTimeout"))?
        .map_err(transport_error)
}
async fn wait_cancel(flag: &Flag) {
    while cancel::check(flag).is_ok() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
fn transport_error(error: reqwest::Error) -> Error {
    // reqwest's display can contain URLs; never expose it at the process boundary.
    Error::new(if error.is_timeout() {
        "RequestTimeout"
    } else {
        "TransportFailed"
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Peer, read_request, response};
    use openssl::ssl::{SslAcceptor, SslFiletype, SslMethod};
    use std::{io::Write, net::TcpListener, sync::atomic::Ordering, thread, time::Instant};

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/http/testdata");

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
    fn independent_tls_peer_checks_root_and_hostname() {
        for mode in ["trusted", "untrusted", "wrong-host"] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut tls = SslAcceptor::mozilla_intermediate(SslMethod::tls()).unwrap();
            tls.set_private_key_file(Path::new(FIXTURES).join("server.key"), SslFiletype::PEM)
                .unwrap();
            tls.set_certificate_chain_file(Path::new(FIXTURES).join("server.pem"))
                .unwrap();
            tls.check_private_key().unwrap();
            let tls = tls.build();
            let peer = thread::spawn(move || {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                socket
                    .set_write_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let Ok(mut stream) = tls.accept(socket) else {
                    return false;
                };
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
