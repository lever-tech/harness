//! Real CLI acceptance of the private phone backend; no proxy, TLS or exposure.
use lh_testkit::Peer;
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::OsStrExt,
            fs::{FileTypeExt, MetadataExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::Instant,
};

const HOST: &str = "phone.example";
const ORIGIN: &str = "https://phone.example";
const RESPONSE_LIMIT: usize = 1024 * 1024;

fn configure(root: &Path, endpoint: &str) {
    lh_testkit::write(
        &root.join("phone.json"),
        lh_testkit::config(json!({
            "endpoint": endpoint, "model": "phone-fixture", "wire": "chat_completions",
            "allow_http": true, "policy": {},
        })),
    );
}

fn command(root: &Path) -> Command {
    let mut command = crate::lh(root);
    command
        .args(["serve", "--config", "phone.json"])
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_RUNTIME_DIR", root)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}

/// The provider accepts another session while a previous response is gated.
/// Returned sockets and queued sockets close on panic; Peer reaps its thread.
struct Provider {
    reached: Receiver<(usize, std::net::TcpStream)>,
    peer: Peer,
}
impl Provider {
    fn start(count: usize) -> Self {
        let (arrived, reached) = mpsc::channel();
        let peer = Peer::serve(count + 1, move |index, stream| {
            if index < count {
                let _ = arrived.send((index, stream.try_clone().unwrap()));
            } else {
                // Capture and finish an unexpected duplicate instead of
                // leaving a runtime waiting for a reply during cleanup.
                let _ = stream.write_all(&lh_testkit::response(&lh_testkit::chat(None)));
            }
        });
        Self { reached, peer }
    }
    fn arrived(&self, expected: usize) -> std::net::TcpStream {
        self.arrived_while(expected, || {})
    }
    fn arrived_while(&self, expected: usize, mut pump: impl FnMut()) -> std::net::TcpStream {
        let mut received = None;
        let url = &self.peer.url;
        // A TUI can fill its PTY while sending/admitting the request. Drain
        // it throughout the provider wait, not only afterwards.
        let arrived = lh_testkit::until(|| {
            pump();
            match self.reached.try_recv() {
                Ok(request) => received.replace(request).is_none(),
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Disconnected) => {
                    panic!("fake provider {url} disconnected before request {expected}")
                }
            }
        });
        assert!(
            arrived,
            "fake provider {url} did not receive request {expected} within {:?}",
            lh_testkit::HANG
        );
        let (index, stream) = received.unwrap();
        assert_eq!(index, expected, "unexpected request order at {url}");
        stream
    }
    fn finish(self) -> Vec<lh_testkit::Captured> {
        self.peer.stop()
    }
}
fn reply(mut stream: std::net::TcpStream) {
    stream
        .write_all(&lh_testkit::response(&lh_testkit::chat(None)))
        .unwrap();
}

/// Even a failed assertion must stop the foreground CLI and its detached
/// autostarted runtime, which owns cleanup of accepted tool work.
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
struct Server {
    process: Process,
    root: PathBuf,
    socket: PathBuf,
}
impl Server {
    fn start(root: &Path) -> Self {
        let socket = root.join("phone.sock");
        let mut command = command(root);
        command
            .arg("--socket")
            .arg(&socket)
            .args(["--origin", ORIGIN]);
        let child = command
            .stderr(fs::File::create(root.join("serve.stderr")).unwrap())
            .spawn();
        let process = Process(child.unwrap());
        let mut server = Self {
            process,
            root: root.into(),
            socket,
        };
        assert!(
            lh_testkit::until(|| {
                let status = server.process.0.try_wait().unwrap();
                assert!(
                    status.is_none(),
                    "serve exited {status:?}: {}",
                    fs::read_to_string(root.join("serve.stderr")).unwrap()
                );
                fs::symlink_metadata(&server.socket)
                    .is_ok_and(|meta| meta.file_type().is_socket() && meta.mode() & 0o7777 == 0o600)
            }),
            "private backend never became ready"
        );
        server
    }
    fn alive(&mut self) {
        assert!(self.process.0.try_wait().unwrap().is_none());
    }
    fn get(&self, path: &str) -> Response {
        self.request("GET", path, None, Some(HOST), Some(ORIGIN), None)
    }
    fn post(&self, path: &str, body: Value) -> Value {
        let json = Some("application/json");
        self.request("POST", path, Some(body), Some(HOST), Some(ORIGIN), json)
            .json(200)
    }
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        host: Option<&str>,
        origin: Option<&str>,
        kind: Option<&str>,
    ) -> Response {
        let mut wire = Wire::request(&self.socket, method, path, body, host, origin, kind);
        let head = wire.head();
        let length: usize = header(&head, "content-length").unwrap().parse().unwrap();
        assert!(length <= RESPONSE_LIMIT, "response too large: {length}");
        let mut body = vec![0; length];
        wire.read_exact(&mut body).unwrap();
        Response { head, body }
    }
    fn landing(&self) -> String {
        let response = self.get("/");
        assert_eq!(response.status(), 200);
        let body = String::from_utf8(response.body).unwrap();
        let after = body.split_once("name=\"lh-session\" content=\"").unwrap().1;
        let id = after.split_once('"').unwrap().0;
        assert!(!id.is_empty());
        format!("/s/{id}/")
    }
    fn events(&self, page: &str) -> Wire {
        let path = format!("{page}view");
        let mut wire = Wire::request(
            &self.socket,
            "GET",
            &path,
            None,
            Some(HOST),
            Some(ORIGIN),
            None,
        );
        let head = wire.head();
        assert!(head.starts_with("HTTP/1.1 200 "), "{head}");
        assert_eq!(header(&head, "content-type"), Some("text/event-stream"));
        wire
    }
    fn idle_runtime(&mut self) {
        let ended = lh_testkit::until(|| lh_testkit::runtime_socket(&self.root).is_none());
        assert!(ended, "unused browser adapters kept the runtime alive");
        self.alive();
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        // Stop admission first. The private runtime is deliberately a new
        // OS session, so killing the foreground process group is not enough.
        let _ = self.process.0.kill();
        let _ = self.process.0.wait();
        stop(&self.root);
    }
}
/// Signal the private runtime a fixture left behind, if it is still running.
pub(super) fn stop(root: &Path) {
    let Some(socket) = lh_testkit::runtime_socket(root) else {
        return;
    };
    stop_runtime(&socket, libc::SIGTERM);
    if !lh_testkit::until(|| lh_testkit::runtime_socket(root).is_none())
        && let Some(socket) = lh_testkit::runtime_socket(root)
    {
        stop_runtime(&socket, libc::SIGKILL);
    }
}
pub(super) fn stop_runtime(path: &Path, signal: libc::c_int) {
    if let Some(pid) = lh_host::socket::runtime_pid(path) {
        // SAFETY: this PID is the peer of a private runtime socket we just
        // connected to, not a PID read from an untrusted/stale file.
        let _ = unsafe { libc::kill(pid, signal) };
    }
}

/// Nonblocking connect bounds even a full Unix-listener backlog. Read/write
/// deadlines below bound the complete HTTP exchange, including slow trickles.
fn connect(path: &Path) -> io::Result<UnixStream> {
    // SAFETY: socket takes no pointers and returns a new descriptor.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful socket call transfers sole ownership here.
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    // SAFETY: only this owned descriptor's close-on-exec flag is changed.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(true)?;
    // SAFETY: sockaddr_un is a plain C structure, initialized before connect.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    assert!(bytes.len() < address.sun_path.len() && !bytes.contains(&0));
    for (to, from) in address.sun_path.iter_mut().zip(bytes) {
        *to = *from as libc::c_char;
    }
    let length =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    #[cfg(target_os = "macos")]
    {
        address.sun_len = length as u8;
    }
    // SAFETY: exact initialized address length and a valid owned descriptor.
    let result =
        unsafe { libc::connect(fd, (&address as *const libc::sockaddr_un).cast(), length) };
    if result != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINPROGRESS) {
            return Err(error);
        }
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let end = Instant::now() + lh_testkit::HANG;
        loop {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::from(ErrorKind::TimedOut));
            }
            // SAFETY: one valid descriptor in locally owned pollfd storage.
            let ready =
                unsafe { libc::poll(&mut descriptor, 1, remaining.as_millis().max(1) as i32) };
            if ready < 0 && io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            if ready <= 0 {
                return Err(io::Error::from(ErrorKind::TimedOut));
            }
            if let Some(error) = stream.take_error()? {
                return Err(error);
            }
            break;
        }
    }
    // Keep Wire operations nonblocking. In particular, do not set socket
    // timeouts after a Unix peer may already have sent and closed its reply.
    Ok(stream)
}
struct Response {
    head: String,
    body: Vec<u8>,
}
impl Response {
    fn status(&self) -> u16 {
        self.head
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap()
    }
    fn json(self, expected: u16) -> Value {
        let body = String::from_utf8_lossy(&self.body);
        assert_eq!(self.status(), expected, "{} {body:?}", self.head);
        serde_json::from_slice(&self.body).unwrap()
    }
}
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}
struct Wire {
    stream: UnixStream,
    end: Instant,
    received: usize,
}
impl Wire {
    fn request(
        socket: &Path,
        method: &str,
        path: &str,
        body: Option<Value>,
        host: Option<&str>,
        origin: Option<&str>,
        kind: Option<&str>,
    ) -> Self {
        let end = Instant::now() + lh_testkit::HANG;
        let mut wire = Self {
            stream: connect(socket).unwrap(),
            end,
            received: 0,
        };
        let body = body.map_or_else(Vec::new, |body| serde_json::to_vec(&body).unwrap());
        assert!(body.len() <= 4096);
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n",
            body.len()
        );
        for (name, value) in [("Host", host), ("Origin", origin), ("Content-Type", kind)] {
            if let Some(value) = value {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
        }
        head.push_str("\r\n");
        wire.write_all(head.as_bytes()).unwrap();
        wire.write_all(&body).unwrap();
        wire
    }
    fn remaining(&self) -> io::Result<std::time::Duration> {
        let remaining = self.end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            Err(io::Error::from(ErrorKind::TimedOut))
        } else {
            Ok(remaining)
        }
    }
    fn wait(&self, events: libc::c_short) -> io::Result<()> {
        loop {
            let remaining = self.remaining()?;
            let mut descriptor = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events,
                revents: 0,
            };
            // SAFETY: one owned stream descriptor in valid local pollfd
            // storage. The timeout is bounded by the overall Wire deadline.
            let ready =
                unsafe { libc::poll(&mut descriptor, 1, remaining.as_millis().max(1) as i32) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if ready == 0 {
                // Millisecond rounding may wake slightly before the deadline.
                continue;
            }
            if descriptor.revents & libc::POLLNVAL != 0 {
                return Err(io::Error::from_raw_os_error(libc::EBADF));
            }
            // HUP/ERR also wake the actual read/write: buffered data must be
            // consumed before EOF, and the operation reports its own error.
            return Ok(());
        }
    }
    fn head(&mut self) -> String {
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            assert!(bytes.len() < 8192, "HTTP response head too large");
            let mut byte = [0];
            self.read_exact(&mut byte).unwrap();
            bytes.push(byte[0]);
        }
        String::from_utf8(bytes).unwrap()
    }
    fn event(&mut self) -> Value {
        loop {
            let mut line = Vec::new();
            while !line.ends_with(b"\n") {
                assert!(line.len() < 64 * 1024, "SSE line too large");
                let mut byte = [0];
                self.read_exact(&mut byte).unwrap();
                line.push(byte[0]);
            }
            let Some(data) = line.strip_prefix(b"data: ") else {
                continue;
            };
            return serde_json::from_slice(data).unwrap();
        }
    }
    fn done(&mut self) {
        loop {
            let event = self.event();
            // The portable wire wraps a log record in `recorded`.
            if event["type"] == "recorded" && event["record"]["type"] == "done" {
                assert_eq!(event["record"]["outcome"], "completed", "{event}");
                assert!(event["record"]["error"].is_null(), "{event}");
                return;
            }
        }
    }
}
impl Read for Wire {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        loop {
            self.remaining()?;
            match self.stream.read(bytes) {
                Ok(count) => {
                    self.received += count;
                    assert!(
                        self.received <= RESPONSE_LIMIT,
                        "HTTP/SSE response too large"
                    );
                    return Ok(count);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => self.wait(libc::POLLIN)?,
                Err(error) => return Err(error),
            }
        }
    }
}
impl Write for Wire {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        loop {
            self.remaining()?;
            match self.stream.write(bytes) {
                Ok(count) => return Ok(count),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => self.wait(libc::POLLOUT)?,
                Err(error) => return Err(error),
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn id(page: &str) -> &str {
    page.strip_prefix("/s/").unwrap().strip_suffix('/').unwrap()
}
fn prompt(server: &Server, page: &str, text: &str) -> Value {
    // Work targets the authority this browser actually observed. Keep an
    // explicit null for idle; omitted fields must never become a fallback.
    let observed = current(server, page);
    let incarnation = observed
        .get("incarnation")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let incarnation = incarnation.expect("control names its runtime incarnation");
    let run = observed
        .get("run")
        .expect("control names its run, null for idle");
    assert!(
        run.is_null() || run.as_u64().is_some_and(|run| run > 0),
        "{observed}"
    );
    let seen = observed.get("seen").and_then(Value::as_u64);
    let seen = seen.expect("control names the observed log cutoff");
    let target = json!({"incarnation": incarnation, "run": run, "seen": seen});
    let accepted = server.post(
        &format!("{page}prompt"),
        json!({"text": text, "target": target}),
    );
    assert_eq!(
        (&accepted["ok"], &accepted["queued"]),
        (&json!(true), &json!(false)),
        "{accepted}"
    );
    assert!(
        accepted["run"].as_u64().is_some_and(|run| run > 0),
        "{accepted}"
    );
    let incarnation = accepted["incarnation"].as_str();
    assert!(incarnation.is_some_and(|id| !id.is_empty()), "{accepted}");
    accepted
}
fn navigate(server: &Server, page: &str, text: &str) -> String {
    let response = server.post(&format!("{page}prompt"), json!({"text": text}));
    assert_eq!(response["ok"], true, "{response}");
    let page = response["navigate"].as_str().unwrap().to_owned();
    assert!(page.starts_with("/s/") && page.ends_with('/'), "{response}");
    page
}
/// The first control a fresh page stream names: what the page posts against.
/// An idle one names no run.
fn current(server: &Server, page: &str) -> Value {
    let mut events = server.events(page);
    loop {
        let mut event = events.event();
        if event["type"] == "control" {
            if event.get("run").is_none() {
                event["run"] = Value::Null;
            }
            return event;
        }
    }
}
fn log_path(root: &Path, page: &str) -> PathBuf {
    root.join("state/lh/sessions")
        .join(id(page))
        .join("conversation.jsonl")
}
fn wait_done(path: &Path) {
    let done = || {
        let text = fs::read_to_string(path).unwrap_or_default();
        let mut records = text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok());
        records.any(|record| record["type"] == "done")
    };
    assert!(
        lh_testkit::until(done),
        "accepted work did not finish after its browser disconnected"
    );
}
fn assert_log(path: &Path, text: &str) {
    let records = lh_testkit::records(path);
    let messages = records.iter().map(|r| &r["message"]);
    let users: Vec<_> = messages
        .filter(|m| m["role"] == "user")
        .map(|m| &m["content"])
        .collect();
    assert_eq!(users, [text]);
    let kinds = |kind: &str| {
        records
            .iter()
            .filter(|r| r["type"] == kind)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds("started").len(), 1);
    let done = kinds("done");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["outcome"], "completed");
    assert!(done[0]["error"].is_null());
}
fn assert_requests(requests: &[lh_testkit::Captured], texts: &[&str]) {
    assert_eq!(
        requests.len(),
        texts.len(),
        "unexpected inference/duplicate request"
    );
    for (request, text) in requests.iter().zip(texts) {
        let body = lh_testkit::body(request);
        let messages = body["messages"].as_array().unwrap().iter();
        let users: Vec<_> = messages
            .filter(|m| m["role"] == "user")
            .map(|m| &m["content"])
            .collect();
        assert_eq!(users, [*text]);
    }
}

#[test]
fn private_phone_pages_navigate_independently_and_stale_cancel_cannot_cross_sessions() {
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(2);
    configure(tmp.path(), &provider.peer.url);
    let server = Server::start(tmp.path());
    let first = server.landing();
    assert_eq!(server.get(&first).status(), 200);
    let mut first_events = server.events(&first);
    let accepted = prompt(&server, &first, "S1 private prompt");
    let first_reply = provider.arrived(0);
    let second = navigate(&server, &first, "/new S2");
    assert_ne!(first, second);
    assert_eq!(server.get(&second).status(), 200);
    let mut second_events = server.events(&second);
    let other = prompt(&server, &second, "S2 private prompt");
    let second_reply = provider.arrived(1);

    // Both turns are held at the provider while navigation happens. Neither
    // the new page nor selecting S1 from S2 retargets either existing URL.
    let third = navigate(&server, &first, "/new S3");
    assert_ne!(third, first);
    assert_ne!(third, second);
    assert_eq!(
        navigate(&server, &second, &format!("/session {}", id(&first))),
        first
    );
    assert_eq!(current(&server, &first)["run"], accepted["run"]);
    assert_eq!(current(&server, &second)["run"], other["run"]);
    reply(first_reply);
    first_events.done();
    let stale = json!({"incarnation": accepted["incarnation"], "run": accepted["run"]});
    assert_eq!(server.post(&format!("{second}cancel"), stale)["ok"], false);
    assert_eq!(current(&server, &second)["run"], other["run"]);
    reply(second_reply);
    second_events.done();
    assert_log(&log_path(tmp.path(), &first), "S1 private prompt");
    assert_log(&log_path(tmp.path(), &second), "S2 private prompt");
    assert_requests(
        &provider.finish(),
        &["S1 private prompt", "S2 private prompt"],
    );
}

#[test]
fn private_phone_entry_releases_idle_runtime_then_autostarts_new_work() {
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(2);
    configure(tmp.path(), &provider.peer.url);
    let mut server = Server::start(tmp.path());
    let pid = server.process.0.id();
    let first = server.landing();
    let events = server.events(&first);
    let old = prompt(&server, &first, "accepted before closing browser");
    let first_reply = provider.arrived(0);
    assert!(lh_testkit::runtime_socket(tmp.path()).is_some());
    drop(events);
    reply(first_reply);
    let old_log = log_path(tmp.path(), &first);
    wait_done(&old_log);
    // No /sessions polling here: that would itself reattach the browser.
    server.idle_runtime();
    assert_log(&old_log, "accepted before closing browser");

    let next = navigate(&server, &first, "/new after idle");
    // Navigation does not eagerly restart execution resources.
    assert!(lh_testkit::runtime_socket(tmp.path()).is_none());
    let new = prompt(
        &server,
        &next,
        "new work after all prior views and jobs ended",
    );
    assert_ne!(new["incarnation"], old["incarnation"]);
    let next_reply = provider.arrived(1);
    let mut next_events = server.events(&next);
    reply(next_reply);
    next_events.done();
    drop(next_events);
    server.idle_runtime();
    assert_eq!(server.process.0.id(), pid);
    let new = "new work after all prior views and jobs ended";
    assert_log(&log_path(tmp.path(), &next), new);
    assert_requests(
        &provider.finish(),
        &["accepted before closing browser", new],
    );
}

#[test]
fn private_phone_cli_enforces_headers_permissions_and_options_before_session_effects() {
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(1);
    configure(tmp.path(), &provider.peer.url);
    let mut server = Server::start(tmp.path());
    let parent = fs::symlink_metadata(tmp.path()).unwrap();
    let socket = fs::symlink_metadata(&server.socket).unwrap();
    assert!(socket.file_type().is_socket());
    assert_eq!(parent.mode() & 0o7777, 0o700);
    assert_eq!(socket.mode() & 0o7777, 0o600);
    // SAFETY: geteuid takes no pointers and has no memory effects.
    let uid = unsafe { libc::geteuid() };
    assert_eq!(parent.uid(), uid);
    assert_eq!(socket.uid(), uid);
    let page = server.landing();
    let log = log_path(tmp.path(), &page);
    // Top-level browser navigation normally omits Origin. The same-user
    // private peer still needs the exact public Host; a wrong Origin is
    // rejected even for GET rather than treated like an omitted one.
    let landing = server.request("GET", "/", None, Some(HOST), None, None);
    assert_eq!(landing.status(), 200);
    let landing_body = String::from_utf8(landing.body).unwrap();
    assert!(landing_body.contains("/boot.mjs"), "{landing_body}");
    let content = format!("content=\"{}\"", &page[3..page.len() - 1]);
    assert!(landing_body.contains(&content), "{landing_body}");
    let shown = server.request("GET", &page, None, Some(HOST), None, None);
    assert_eq!(shown.status(), 200);
    // GET, then POST with a navigation command, which needs no runtime
    // observation: it checks POST's stricter Origin guard without first
    // starting a runtime. Neither writes a log or starts a runtime.
    let (other, elsewhere) = (Some("elsewhere.example"), Some("https://elsewhere.example"));
    let (host, origin, plain) = (Some(HOST), Some(ORIGIN), Some("http://phone.example"));
    let forbidden = [
        ("GET", None, None, "InvalidHost"),
        ("GET", other, None, "InvalidHost"),
        ("GET", host, elsewhere, "InvalidOrigin"),
        ("POST", None, origin, "InvalidHost"),
        ("POST", other, origin, "InvalidHost"),
        ("POST", host, None, "InvalidOrigin"),
        ("POST", host, elsewhere, "InvalidOrigin"),
        ("POST", host, plain, "InvalidOrigin"),
    ];
    let prompt_path = format!("{page}prompt");
    let navigation = || Some(json!({"text": "/new forbidden navigation"}));
    for (method, host, origin, error) in forbidden {
        let rejected = match method {
            "GET" => server.request(method, &page, None, host, origin, None),
            _ => server.request(
                method,
                &prompt_path,
                navigation(),
                host,
                origin,
                Some("application/json"),
            ),
        };
        assert_eq!(rejected.json(403)["error"], error);
        assert!(!log.exists());
        assert!(lh_testkit::runtime_socket(tmp.path()).is_none());
    }
    let text = Some(json!({"text": "/new invalid content type"}));
    let rejected = server.request("POST", &prompt_path, text, host, origin, Some("text/plain"));
    assert_eq!(rejected.json(400)["error"], "InvalidContentType");
    assert!(!log.exists());

    // Exact public headers do admit work, using the same private socket.
    let mut events = server.events(&page);
    prompt(&server, &page, "authorized private backend prompt");
    reply(provider.arrived(0));
    events.done();
    drop(events);
    server.idle_runtime();
    let before = fs::read(&log).unwrap();
    let session = log.parent().unwrap();
    // Set, not created, so the fixtures' private umask cannot narrow it.
    let public = tmp.path().join("public");
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let o = "--origin https://phone.example";
    for (options, expected) in [
        ("--socket rejected.sock", "InvalidInvocation"),
        (o, "InvalidInvocation"),
        (
            &format!("--socket rejected.sock {o} --bind 127.0.0.1"),
            "InvalidInvocation",
        ),
        (
            &format!("--socket rejected.sock {o} --port 0"),
            "InvalidInvocation",
        ),
        ("--bind 0.0.0.0 --port 0", "UnsafeBind"),
        ("--bind :: --port 0", "UnsafeBind"),
        (
            "--socket rejected.sock --origin http://phone.example",
            "InvalidOrigin",
        ),
        (
            &format!("--socket public/rejected.sock {o}"),
            "UnsafePermissions",
        ),
    ] {
        let mut command = command(tmp.path());
        command
            .arg("--session")
            .arg(session)
            .args(["--model", "must-not-be-recorded"]);
        command.args(options.split(' '));
        let mut child = Process(
            command
                .stderr(fs::File::create(tmp.path().join("rejected.stderr")).unwrap())
                .spawn()
                .unwrap(),
        );
        let exited = lh_testkit::until(|| child.0.try_wait().unwrap().is_some());
        assert!(exited, "invalid serve options hung: {options:?}");
        let status = child.0.wait().unwrap();
        let stderr = fs::read_to_string(tmp.path().join("rejected.stderr")).unwrap();
        assert!(!status.success(), "accepted unsafe options: {options:?}");
        assert!(stderr.contains(expected), "{options:?}: {stderr}");
        // Rejected options did not change the session.
        assert_eq!(fs::read(&log).unwrap(), before, "{options:?}");
        assert!(!tmp.path().join("rejected.sock").exists());
        assert!(!tmp.path().join("public/rejected.sock").exists());
        assert!(lh_testkit::runtime_socket(tmp.path()).is_none());
    }
    server.alive();
    assert_log(&log, "authorized private backend prompt");
    assert_requests(&provider.finish(), &["authorized private backend prompt"]);
}

#[test]
fn private_phone_answers_a_terminal_turn_then_starts_fresh_work_after_runtime_exit() {
    let tmp = lh_testkit::tempdir();
    let provider = Provider::start(3);
    configure(tmp.path(), &provider.peer.url);
    let config_path = tmp.path().join("phone.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["profiles"]["fixture"]["environment"] = json!(["/bin/sh", "-c"]);
    lh_testkit::write(&config_path, config);

    let session = tmp.path().join("state/lh/sessions/terminal-phone");
    assert!(session.is_absolute() && !session.exists());
    let args = [
        "--config",
        "phone.json",
        "--session",
        session.to_str().unwrap(),
    ];
    let mut terminal = super::tui::Pty::start(tmp.path(), &args);
    terminal.until(&format!("{} v{}", lh_host::TITLE, lh_host::VERSION));
    let terminal_prompt = "let the private phone approve this terminal turn";
    terminal.send(format!("{terminal_prompt}\r").as_bytes());
    let call_id = "terminal-private-phone-approval";
    let shell = "printf x >> terminal-phone-approved";
    let mut first_reply = provider.arrived_while(0, || terminal.read());
    let call = lh_testkit::chat(Some(json!([lh_testkit::call(0, call_id, shell)])));
    first_reply.write_all(&lh_testkit::response(&call)).unwrap();
    drop(first_reply);
    terminal.until(&format!("? {shell}"));
    terminal.until("y runs it once");
    let side_effect = tmp.path().join("terminal-phone-approved");
    assert!(!side_effect.exists());

    // This is another real CLI process, joining the terminal's existing
    // authority by its exact session URL, not submitting the prompt again.
    let mut server = Server::start(tmp.path());
    let server_pid = server.process.0.id();
    let page = "/s/terminal-phone/";
    assert_eq!(server.get(page).status(), 200);
    let mut events = server.events(page);
    let question = loop {
        let event = events.event();
        if event["type"] == "approval" {
            assert_eq!(event["tool_call_id"], call_id);
            assert_eq!(event["call"], shell);
            assert!(event["id"].as_u64().is_some_and(|id| id > 0));
            break event;
        }
    };
    let observed = current(&server, page);
    assert_eq!(observed["incarnation"], question["incarnation"]);
    assert_eq!(observed["run"], question["run"]);
    assert!(
        !side_effect.exists(),
        "a passive phone view approved the call"
    );
    let answer = json!({
        "incarnation": question["incarnation"], "run": question["run"],
        "id": question["id"], "choice": "allow",
    });
    let path = format!("{page}answer");
    assert_eq!(server.post(&path, answer.clone())["ok"], true);
    assert_eq!(server.post(&path, answer)["ok"], false);
    let mut continuation = provider.arrived_while(1, || terminal.read());
    assert_eq!(fs::read(&side_effect).unwrap(), b"x");
    loop {
        let event = events.event();
        if event["type"] == "resolved" && event["id"] == question["id"] {
            break;
        }
    }
    // While the final provider reply is still held, the original terminal
    // must have left its approval screen and accept an ordinary draft.
    terminal.absent("y runs it once");
    terminal.send(b"resolution is visible");
    terminal.until("resolution is visible");
    terminal.send(b"\x15");
    let final_answer = "terminal turn completed after private phone approval";
    let final_stream = lh_testkit::events(&[json!({"choices":[{
        "index": 0, "delta": {"content": final_answer}, "finish_reason": "stop",
    }]})])
        + "data: [DONE]\n\n";
    continuation
        .write_all(&lh_testkit::response(&final_stream))
        .unwrap();
    drop(continuation);
    terminal.until(final_answer);
    terminal.idle();
    events.done();
    let old_log = log_path(tmp.path(), page);
    assert_log(&old_log, terminal_prompt);
    let records = lh_testkit::records(&old_log);
    let policies: Vec<_> = records.iter().filter(|r| r["type"] == "policy").collect();
    assert_eq!(policies.len(), 1);
    assert_eq!(policies[0]["tool_call_id"], call_id);
    assert_eq!(policies[0]["decision"], "ask");
    assert_eq!(policies[0]["approval"], "allow_once");
    let messages: Vec<_> = records.iter().map(|r| &r["message"]).collect();
    let tools: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["tool_call_id"], call_id);
    assert_eq!(tools[0]["result"]["status"], "exited");
    assert!(
        messages
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"] == final_answer)
    );
    terminal.quit();
    drop(terminal);
    drop(events);
    server.idle_runtime();
    let old_bytes = fs::read(&old_log).unwrap();

    let fresh = navigate(&server, page, "/new fresh phone work after terminal exit");
    assert_ne!(fresh, page);
    // Navigation does not eagerly start a runtime.
    assert!(lh_testkit::runtime_socket(tmp.path()).is_none());
    let mut fresh_events = server.events(&fresh);
    let fresh_prompt = "fresh phone work with no old terminal or runtime";
    let accepted = prompt(&server, &fresh, fresh_prompt);
    assert_ne!(accepted["incarnation"], question["incarnation"]);
    reply(provider.arrived(2));
    fresh_events.done();
    drop(fresh_events);
    server.idle_runtime();
    assert_eq!(server.process.0.id(), server_pid);
    assert_log(&log_path(tmp.path(), &fresh), fresh_prompt);
    assert_eq!(fs::read(&old_log).unwrap(), old_bytes);
    assert_eq!(fs::read(&side_effect).unwrap(), b"x");
    assert_requests(
        &provider.finish(),
        &[terminal_prompt, terminal_prompt, fresh_prompt],
    );
}
