//! A minimal HTTP/1.1 server: one request per connection, no TLS, no
//! keep-alive, no compression. The request head and every body read are
//! bounded, and a connection that stops talking is dropped.
use crate::{
    error::{Error, Result},
    file, text,
};
use serde::Serialize;
use std::{
    io::{self, BufReader, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::fd::AsRawFd,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

/// Bytes of a request line and its headers together, and how many headers.
const HEAD_LIMIT: usize = 8 * 1024;
const HEADERS: usize = 32;
/// Bytes of a request body: a prompt, and the JSON around it.
pub const BODY_LIMIT: usize = crate::conversation::PROMPT_LIMIT + 4 * 1024;
/// Timeout of each blocking socket read or write, not the whole request.
const TIMEOUT: Duration = Duration::from_secs(30);
/// Connections answered at once; further ones are refused. A browser holds
/// one open for the event stream.
const CONNECTIONS: usize = 16;
/// How long the accept loop waits for a connection between two looks at the
/// stop flag. The same wait is how often it looks at what it serves, so a
/// reader that follows a log costs one look a second.
const POLL_MS: libc::c_int = 1000;

/// What one request asks: the method, the target, its headers, and its body.
pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
impl Request {
    /// The path of the target, without its query.
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
    /// The value of the header `name`, lowercased, when it came once.
    pub fn header(&self, name: &str) -> Option<&str> {
        let mut found = (self.headers.iter()).filter(|(key, _)| key == name);
        let value = found.next()?.1.as_str();
        found.next().is_none().then_some(value)
    }
    /// The query's `name` value, as written: every value lh reads is a number
    /// or a plain name, so nothing is percent-decoded.
    pub fn query(&self, name: &str) -> Option<&str> {
        let query = self.target.split_once('?')?.1;
        let mut values = (query.split('&'))
            .filter_map(|pair| pair.split_once('='))
            .filter(|(key, _)| *key == name)
            .map(|(_, value)| value);
        let value = values.next()?;
        values.next().is_none().then_some(value)
    }
}
/// Whether the client has closed its end: a stream that is readable and
/// holds nothing is gone, and nothing more would reach it.
pub fn gone(stream: &TcpStream) -> bool {
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid descriptor in pollfd storage this call owns.
    let ready = unsafe { libc::poll(&mut fd, 1, 0) };
    ready > 0 && matches!(stream.peek(&mut [0u8; 1]), Ok(0))
}

/// One request, and the connection to answer on: the whole response, its head
/// included, is the handler's.
pub type Handler = dyn Fn(Request, TcpStream) + Send + Sync;

/// Accept connections until `stop`, answering each on its own thread, and
/// call `tick` after a wait with nothing to accept: what follows a log needs
/// no thread and no timer of its own. A connection that fails ends alone;
/// one over the limit is told so.
pub fn listen(
    listener: TcpListener,
    stop: &AtomicBool,
    handle: Arc<Handler>,
    tick: &dyn Fn(),
) -> Result<()> {
    listener.set_nonblocking(true)?;
    let live = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) if live.load(Ordering::Relaxed) >= CONNECTIONS => {
                let _ = refuse(stream);
            }
            Ok((stream, _)) => {
                live.fetch_add(1, Ordering::Relaxed);
                let (handle, counted) = (Arc::clone(&handle), Arc::clone(&live));
                let spawned = thread::Builder::new().name("http".into()).spawn(move || {
                    let _ = one(stream, &*handle);
                    counted.fetch_sub(1, Ordering::Relaxed);
                });
                if spawned.is_err() {
                    live.fetch_sub(1, Ordering::Relaxed);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                wait(&listener)?;
                tick();
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Wait for a connection, or for the poll interval to pass, so the loop sees
/// the stop flag and looks at what it serves. A timeout is a wait, not a
/// reading of the clock: this loop measures nothing.
fn wait(listener: &TcpListener) -> Result<()> {
    let mut fd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid descriptor in pollfd storage this call owns.
    let ready = unsafe { libc::poll(&mut fd, 1, POLL_MS) };
    match ready {
        -1 => {
            let error = io::Error::last_os_error();
            // A signal is not a failure: the stop flag decides.
            match error.kind() {
                io::ErrorKind::Interrupted => Ok(()),
                _ => Err(error.into()),
            }
        }
        _ => Ok(()),
    }
}
/// Read one request from `stream` and let `handle` answer it.
fn one(mut stream: TcpStream, handle: &Handler) -> Result<()> {
    // On macOS accept inherits the listener's nonblocking mode. Request
    // reads use timeouts, not WouldBlock: a header may arrive in pieces.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let request = match read(&mut stream) {
        Ok(request) => request,
        Err(error) => {
            let _ = json(
                &mut stream,
                status(&error),
                &serde_json::json!({"error": error.name()}),
            );
            return Err(error);
        }
    };
    handle(request, stream);
    Ok(())
}
/// Tell a client lh is at its limit, then let it go.
fn refuse(mut stream: TcpStream) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    reply(
        &mut stream,
        503,
        "application/json",
        b"{\"error\":\"TooManyConnections\"}",
    )
}

/// One request: its line, its headers, and its body.
fn read(stream: &mut impl Read) -> Result<Request> {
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
        // Keep our byte limits and no-controls target policy local.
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
    // Release the raw head before allocating its body.
    drop(head);
    let mut length = None;
    for (name, value) in &headers {
        if name == "transfer-encoding" {
            // No chunked/other transfer coding, even when CL is also present.
            return Err(Error::new("InvalidRequest"));
        }
        if name == "content-length" {
            // A single decimal field: no duplicate, sign, list or Unicode OWS.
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
    if length > BODY_LIMIT {
        return Err(Error::new("BodyTooLong"));
    }
    let mut body = vec![0; length];
    reader
        .read_exact(&mut body)
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => Error::new("InvalidRequest"),
            _ => error.into(),
        })?;
    Ok(Request {
        method,
        target,
        headers,
        body,
    })
}

/// Write one response and flush it: the connection closes after it.
pub fn reply(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\n\
         cache-control: no-store\r\nx-content-type-options: nosniff\r\n\
         content-security-policy: frame-ancestors 'none'\r\nx-frame-options: DENY\r\n\
         connection: close\r\n\r\n",
        reason(status),
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}
/// A JSON response.
pub fn json(stream: &mut TcpStream, status: u16, value: &impl Serialize) -> Result<()> {
    reply(
        stream,
        status,
        "application/json",
        &serde_json::to_vec(value)?,
    )
}
/// The head of an event stream: no length, since only its end ends it.
pub fn events(stream: &mut TcpStream) -> Result<()> {
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                cache-control: no-store\r\nx-accel-buffering: no\r\n\
                connection: close\r\n\r\n";
    stream.write_all(head.as_bytes())?;
    stream.flush()?;
    Ok(())
}
/// The status a failure is answered with: what the caller did wrong, else
/// that lh could not do it.
pub fn status(error: &Error) -> u16 {
    match error.name() {
        "NotFound" | "FileNotFound" | "UnknownSession" | "NotRegularFile" => 404,
        "MethodNotAllowed" => 405,
        "InvalidHost" | "InvalidOrigin" => 403,
        "Busy" | "SessionBusy" | "QueueFull" => 409,
        "BodyTooLong" | "RequestTooLong" | "PromptLimit" | "InputLimit" | "RecordLimit" => 413,
        "UnknownCommand"
        | "InvalidArgument"
        | "InvalidRequest"
        | "InvalidPrompt"
        | "InvalidJson"
        | "InvalidUtf8"
        | "InvalidName"
        | "InvalidEffort"
        | "UnknownProfile"
        | "InvalidContentType"
        | "UnsupportedCommand"
        | "NothingToRewind"
        | "SessionChanged"
        | "InvalidSession"
        | "SessionProfileMismatch" => 400,
        _ => 500,
    }
}
fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Content Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(bytes: &[u8]) -> Result<Request> {
        read(&mut io::Cursor::new(bytes))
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
            assert_eq!(
                parse(request).err().unwrap().name(),
                "InvalidRequest",
                "{request:?}"
            );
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
            assert_eq!(
                parse(request.as_bytes()).err().unwrap().name(),
                "InvalidRequest",
                "{fields}"
            );
        }
    }

    #[test]
    fn raw_destinations_duplicate_guards_and_supported_bodies_are_preserved() {
        for target in [
            "/cancel#ignored",
            "/events?from=7#raw",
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
            assert_eq!(
                parsed
                    .headers
                    .iter()
                    .filter(|(name, _)| name == "host")
                    .count(),
                2
            );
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
                assert_eq!(parse(&request).err().unwrap().name(), "BodyTooLong");
            }
        }
    }

    #[test]
    fn incomplete_requests_are_client_errors_and_all_read_splits_work() {
        let request = b"POST /prompt HTTP/1.1\r\ncontent-length: 6\r\n\r\nabcdef";
        for length in 0..request.len() {
            assert_eq!(
                parse(&request[..length]).err().unwrap().name(),
                "InvalidRequest",
                "prefix {length}"
            );
        }
        for split in 0..=request.len() {
            let mut input =
                io::Cursor::new(&request[..split]).chain(io::Cursor::new(&request[split..]));
            let parsed = read(&mut input).unwrap();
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
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            client.set_read_timeout(Some(TIMEOUT)).unwrap();
            let (accepted, _) = listener.accept().unwrap();
            client
                .write_all(format!("POST /cancel HTTP/1.1\r\n{fields}\r\n\r\n").as_bytes())
                .unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            let called = Arc::new(AtomicBool::new(false));
            let handled = Arc::clone(&called);
            let result = one(accepted, &move |_, mut stream| {
                handled.store(true, Ordering::Relaxed);
                reply(&mut stream, 200, "text/plain", b"called").unwrap();
            });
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
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        // Reproduce the mode macOS inherits from a nonblocking listener.
        accepted.set_nonblocking(true).unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .unwrap();
        one(accepted, &|_, mut stream| {
            // SAFETY: F_GETFL only inspects the flags of this live socket.
            let flags = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_GETFL) };
            assert_ne!(flags, -1);
            assert_eq!(flags & libc::O_NONBLOCK, 0);
            reply(&mut stream, 200, "text/plain", b"ok").unwrap();
        })
        .unwrap();
        client.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.ends_with("\r\n\r\nok"));
    }
}
