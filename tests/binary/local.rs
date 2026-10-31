//! Real loopback CLI entry: the private startup file, not TCP reachability,
//! grants browser control. No proxy, TLS, or external provider is involved.
use lh_testkit::{Captured, Peer};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, ErrorKind, Read, Write},
    net::{SocketAddr, TcpStream},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    time::Instant,
};

struct Local {
    child: Child,
    root: PathBuf,
    address: SocketAddr,
    host: String,
    link: PathBuf,
    secret: String,
}
impl Local {
    fn start(root: &Path, session: &Path) -> Self {
        Self::start_port(root, session, 0)
    }
    fn start_port(root: &Path, session: &Path, port: u16) -> Self {
        let stderr = root.join("local.stderr");
        let mut command = crate::lh(root);
        command
            .args([
                "serve",
                "--config",
                "local.json",
                "--bind",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--session",
            ])
            .arg(session)
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_RUNTIME_DIR", root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr).unwrap());
        let argv: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let child = command.spawn().unwrap();
        // Install cleanup before readiness assertions or private-file parsing.
        let mut local = Self {
            child,
            root: root.into(),
            address: "127.0.0.1:0".parse().unwrap(),
            host: String::new(),
            link: PathBuf::new(),
            secret: String::new(),
        };
        let mut link = None;
        assert!(
            lh_testkit::until(|| {
                let text = fs::read_to_string(&stderr).unwrap();
                assert!(
                    local.child.try_wait().unwrap().is_none(),
                    "local serve exited: {text}"
                );
                if !text.ends_with('\n') {
                    return false;
                }
                let path = PathBuf::from(
                    text.trim_end()
                        .strip_prefix("lh: ")
                        .expect("startup must announce only its private link path"),
                );
                if !path.is_file() {
                    return false;
                }
                link = Some(path);
                true
            }),
            "local serve never announced its startup file"
        );
        let link = link.unwrap();
        assert!(link.starts_with(root.join("state/lh")));
        let metadata = fs::symlink_metadata(&link).unwrap();
        assert!(metadata.file_type().is_file());
        assert_eq!(metadata.mode() & 0o7777, 0o600);
        // SAFETY: geteuid takes no pointers and has no memory effects.
        assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
        let html = fs::read_to_string(&link).unwrap();
        assert!(html.len() < 8192);
        // The private file has no raw/fallback href. Only qualified desktop
        // browsers can create its clickable link after evaluating the gate.
        assert!(!html.contains("href=\""));
        let url: String = serde_json::from_str(
            html.split_once("const entry = ")
                .unwrap()
                .1
                .split_once(';')
                .unwrap()
                .0,
        )
        .unwrap();
        let (authority, secret) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once("/#cap=")
            .unwrap();
        let (name, port) = authority.rsplit_once(':').unwrap();
        let nonce = name
            .strip_prefix("lh-")
            .unwrap()
            .strip_suffix(".localhost")
            .unwrap();
        assert_eq!(nonce.len(), 40);
        assert!(
            nonce
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );
        local.address = SocketAddr::from(([127, 0, 0, 1], port.parse::<u16>().unwrap()));
        local.host = authority.into();
        local.link = link.clone();
        assert_ne!(local.address.port(), 0);
        assert_eq!(secret.len(), 43);
        assert!(
            secret
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        );
        local.secret = secret.into();
        let announcement = fs::read_to_string(&stderr).unwrap();
        assert_eq!(announcement, format!("lh: {}\n", link.display()));
        assert!(!announcement.contains(&local.secret));
        assert!(!announcement.contains("http://"));
        assert!(argv.iter().all(|arg| !arg.contains(&local.secret)));
        local
    }
    fn request(
        &self,
        method: &str,
        path: &str,
        authorization: &[&str],
        body: Option<Value>,
    ) -> (Captured, TcpStream) {
        self.request_authority(
            method,
            path,
            authorization,
            body,
            &self.host,
            Some(&format!("http://{}", self.host)),
        )
    }
    fn request_authority(
        &self,
        method: &str,
        path: &str,
        authorization: &[&str],
        body: Option<Value>,
        host: &str,
        origin: Option<&str>,
    ) -> (Captured, TcpStream) {
        let end = Instant::now() + lh_testkit::HANG;
        let stream = TcpStream::connect_timeout(&self.address, lh_testkit::HANG).unwrap();
        stream.set_nonblocking(true).unwrap();
        let mut connection = Connection { stream, end };
        let body = body.map_or_else(Vec::new, |body| serde_json::to_vec(&body).unwrap());
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        if let Some(origin) = origin {
            head.push_str(&format!("Origin: {origin}\r\n"));
        }
        for value in authorization {
            head.push_str(&format!("Authorization: {value}\r\n"));
        }
        head.push_str("\r\n");
        assert!(head.len() + body.len() <= 8192);
        connection.send(head.as_bytes());
        connection.send(&body);
        // Reuse the fixture's bounded header/content-length reader. SSE has
        // no length: its returned socket can pin the view until explicitly dropped.
        let response = lh_testkit::read_request(&mut connection);
        (response, connection.stream)
    }
    fn authorized(&self, method: &str, path: &str, body: Option<Value>) -> (Captured, TcpStream) {
        self.request(method, path, &[&format!("Bearer {}", self.secret)], body)
    }
    fn idle(&mut self) {
        assert!(
            lh_testkit::until(|| lh_testkit::runtime_socket(&self.root).is_none()),
            "local adapters retained an unused runtime"
        );
        assert!(self.child.try_wait().unwrap().is_none());
    }
}
impl Drop for Local {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        crate::phone::stop(&self.root);
    }
}

/// One concrete TCP exchange with a single deadline, including partial I/O.
/// HTTP framing and its size bounds remain in the existing support reader.
struct Connection {
    stream: TcpStream,
    end: Instant,
}
impl Connection {
    fn wait(&self, events: libc::c_short) -> io::Result<()> {
        loop {
            let remaining = self.end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            let mut descriptor = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events,
                revents: 0,
            };
            // SAFETY: one valid owned descriptor and writable local pollfd;
            // the timeout is bounded by this exchange's overall deadline.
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
                continue;
            }
            if descriptor.revents & libc::POLLNVAL != 0 {
                return Err(io::Error::from_raw_os_error(libc::EBADF));
            }
            return Ok(()); // The following I/O reports EOF/HUP/ERR itself.
        }
    }
    fn send(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            self.wait(libc::POLLOUT).unwrap();
            match self.stream.write(bytes) {
                Ok(0) => panic!("local HTTP socket closed while writing"),
                Ok(count) => bytes = &bytes[count..],
                Err(error)
                    if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                Err(error) => panic!("local HTTP write: {error}"),
            }
        }
    }
}
impl Read for Connection {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        loop {
            self.wait(libc::POLLIN)?;
            match self.stream.read(bytes) {
                Err(error)
                    if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                result => return result,
            }
        }
    }
}
fn status(response: &Captured) -> u16 {
    response
        .head
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap()
}
fn decoded(response: Captured, expected: u16) -> Value {
    assert_eq!(
        status(&response),
        expected,
        "{} {}",
        response.head,
        String::from_utf8_lossy(&response.body)
    );
    serde_json::from_slice(&response.body).unwrap()
}
fn public_shell(local: &Local, page: &str, prompt: &str) -> Vec<u8> {
    // `/` serves the client that shipped before the page, and every session
    // path serves one page: the two must each be the same for every id, and
    // neither may name the session it was served for.
    let (root, _) = local.request("GET", "/", &[], None);
    assert_eq!(status(&root), 200);
    let mut shell = None;
    for path in [page, "/s/nonexistent-local-session/"] {
        let (response, _) = local.request("GET", path, &[], None);
        assert_eq!(status(&response), 200, "{path}");
        let text = String::from_utf8_lossy(&response.body);
        assert!(!text.contains(&local.secret));
        assert!(!text.contains(prompt));
        assert!(!text.contains(page));
        if let Some(shell) = &shell {
            assert_eq!(
                &response.body, shell,
                "public shells disclose selection: {path}"
            );
        } else {
            shell = Some(response.body);
        }
    }
    let shell = shell.unwrap();
    assert_ne!(root.body, shell, "/ keeps the client it shipped with");
    shell
}
fn exact_authority(local: &Local, page: &str) {
    let origin = format!("http://{}", local.host);
    let bearer = format!("Bearer {}", local.secret);
    for path in ["/", page, "/commands"] {
        for host in [
            format!("127.0.0.1:{}", local.address.port()),
            format!("localhost:{}", local.address.port()),
            format!("[::1]:{}", local.address.port()),
            format!("lh-other.localhost:{}", local.address.port()),
            local.host.rsplit_once(':').unwrap().0.to_owned(),
        ] {
            let response = local
                .request_authority("GET", path, &[&bearer], None, &host, Some(&origin))
                .0;
            assert_eq!(decoded(response, 403)["error"], "InvalidHost");
        }
        let response = local
            .request_authority(
                "GET",
                path,
                &[&bearer],
                None,
                &local.host,
                Some("http://localhost:8790"),
            )
            .0;
        assert_eq!(decoded(response, 403)["error"], "InvalidOrigin");
    }
    assert_eq!(
        std::net::TcpListener::bind(local.address)
            .unwrap_err()
            .raw_os_error(),
        Some(libc::EADDRINUSE)
    );
    match std::net::TcpListener::bind(("::1", local.address.port())) {
        Err(error) if error.raw_os_error() == Some(libc::EADDRNOTAVAIL) => {
            eprintln!("IPv6 exclusivity unavailable: loopback EADDRNOTAVAIL");
        }
        Err(error) => assert_eq!(error.raw_os_error(), Some(libc::EADDRINUSE)),
        Ok(_) => panic!("local serve did not exclusively acquire IPv6"),
    }
}
fn unauthorized(local: &Local, page: &str, unchanged: Option<(&Path, &[u8])>) {
    let bearer = format!("Bearer {}", local.secret);
    for (method, path) in [
        ("POST", "/".to_owned()),
        ("POST", page.to_owned()),
        ("GET", "/commands".to_owned()),
        ("GET", format!("{page}sessions")),
        ("GET", format!("{page}view")),
        ("GET", format!("{page}artifact/tool-0.bin")),
        ("POST", format!("{page}prompt")),
        ("POST", format!("{page}answer")),
        ("POST", format!("{page}cancel")),
    ] {
        for credentials in 0..4 {
            let fields = match credentials {
                0 | 3 => vec![],
                1 => vec!["Bearer wrong"],
                _ => vec![bearer.as_str(), bearer.as_str()],
            };
            let target = if credentials == 3 {
                format!("{path}?cap={}", local.secret)
            } else {
                path.clone()
            };
            let (response, _) = local.request(method, &target, &fields, None);
            assert_eq!(decoded(response, 401)["error"], "Unauthorized");
            assert!(
                lh_testkit::runtime_socket(&local.root).is_none(),
                "unauthorized {method} {path} attached an authority"
            );
            if let Some((log, bytes)) = unchanged {
                assert_eq!(fs::read(log).unwrap(), bytes);
            } else {
                assert!(!local.root.join("state/lh/sessions/local-selected").exists());
            }
            assert!(
                !local
                    .root
                    .join("state/lh/sessions/nonexistent-local-session")
                    .exists()
            );
        }
    }
    // GET shells are deliberately public when no header is supplied, even
    // with a query token. Supplying bad/ambiguous authorization is a 401.
    for path in ["/", page] {
        for fields in [vec!["Bearer wrong"], vec![bearer.as_str(), bearer.as_str()]] {
            assert_eq!(
                decoded(local.request("GET", path, &fields, None).0, 401)["error"],
                "Unauthorized"
            );
        }
        let plain = local.request("GET", path, &[], None).0;
        let query = local
            .request("GET", &format!("{path}?cap={}", local.secret), &[], None)
            .0;
        assert_eq!(status(&query), 200);
        assert_eq!(plain.body, query.body);
    }
}

#[test]
fn local_cli_uses_a_private_capability_file_before_any_session_control_or_mutation() {
    let tmp = lh_testkit::tempdir();
    let peer = Peer::serve(2, |_, stream| {
        let _ = stream.write_all(&lh_testkit::response(&lh_testkit::chat(None)));
    });
    lh_testkit::write(
        &tmp.path().join("local.json"),
        lh_testkit::config(json!({
            "endpoint": peer.url, "model": "local-fixture", "wire": "chat_completions",
            "allow_http": true, "policy": {},
        })),
    );
    let selected = tmp.path().join("state/lh/sessions/local-selected");
    let mut local = Local::start(tmp.path(), &selected);
    let page = "/s/local-selected/";
    let prompt = "private local capability acceptance prompt";
    public_shell(&local, page, prompt);
    exact_authority(&local, page);
    unauthorized(&local, page, None);
    let bootstrap = decoded(local.authorized("GET", "/", None).0, 200);
    assert_eq!(bootstrap["navigate"], page);
    assert!(decoded(local.authorized("GET", "/commands", None).0, 200).is_array());
    let navigation = decoded(
        local
            .authorized(
                "POST",
                &format!("{page}prompt"),
                Some(json!({"text":"/new local accepted"})),
            )
            .0,
        200,
    );
    let fresh = navigation["navigate"].as_str().unwrap();
    assert_ne!(fresh, page);
    let (events, stream) = local.authorized("GET", &format!("{fresh}view"), None);
    assert_eq!(status(&events), 200);
    let observed = decoded(
        local.authorized("GET", &format!("{fresh}sessions"), None).0,
        200,
    );
    assert!(observed["incarnation"].is_string());
    assert!(observed.get("run").unwrap().is_null());
    assert!(observed["seen"].is_u64());
    let accepted = decoded(local.authorized("POST", &format!("{fresh}prompt"), Some(json!({
        "text": prompt, "target": {"incarnation": observed["incarnation"], "run": observed["run"], "seen": observed["seen"]},
    }))).0, 200);
    assert_eq!(accepted["ok"], true);
    assert_eq!(accepted["receipt"]["queued"], false);
    let id = fresh
        .strip_prefix("/s/")
        .unwrap()
        .strip_suffix('/')
        .unwrap();
    let log = tmp
        .path()
        .join("state/lh/sessions")
        .join(id)
        .join("conversation.jsonl");
    assert!(
        lh_testkit::until(|| fs::read_to_string(&log).is_ok_and(|text| text
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|record| record["type"] == "done"))),
        "authorized local prompt never completed"
    );
    drop(stream);
    local.idle();
    let records = lh_testkit::records(&log);
    assert_eq!(records.iter().filter(|r| r["type"] == "started").count(), 1);
    let done: Vec<_> = records.iter().filter(|r| r["type"] == "done").collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["outcome"], "completed");
    assert!(done[0]["error"].is_null());
    let before = fs::read(&log).unwrap();
    public_shell(&local, fresh, prompt);
    unauthorized(&local, fresh, Some((&log, &before)));
    // A listener collision must be diagnosed before --model can append a
    // frame to the completed session. Reuse the held, actual ephemeral port.
    let rejected = lh_testkit::output(crate::lh(tmp.path()).args([
        "serve",
        "--config",
        "local.json",
        "--bind",
        "127.0.0.1",
        "--port",
        &local.address.port().to_string(),
        "--session",
        log.parent().unwrap().to_str().unwrap(),
        "--model",
        "must-not-be-recorded",
    ]));
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains(&io::Error::from_raw_os_error(libc::EADDRINUSE).to_string()),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert_eq!(fs::read(&log).unwrap(), before);
    assert!(
        !fs::read_to_string(tmp.path().join("local.stderr"))
            .unwrap()
            .contains(&local.secret)
    );
    local.idle();
    let port = local.address.port();
    let old_host = local.host.clone();
    let old_secret = local.secret.clone();
    let link = local.link.clone();
    drop(local);
    let startup = fs::read(&link).unwrap();
    match std::net::TcpListener::bind(("::1", port)) {
        Ok(squatter) => {
            let refused = lh_testkit::output(crate::lh(tmp.path()).args([
                "serve",
                "--config",
                "local.json",
                "--bind",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--session",
                log.parent().unwrap().to_str().unwrap(),
                "--model",
                "must-not-be-recorded",
            ]));
            assert!(!refused.status.success());
            assert!(
                String::from_utf8_lossy(&refused.stderr)
                    .contains(&io::Error::from_raw_os_error(libc::EADDRINUSE).to_string())
            );
            assert_eq!(fs::read(&log).unwrap(), before);
            assert!(
                fs::read(&link).unwrap() == startup,
                "refused acquisition changed the private startup file"
            );
            drop(squatter);
        }
        Err(error) if error.raw_os_error() == Some(libc::EADDRNOTAVAIL) => {
            eprintln!("IPv6 port-squat regression unavailable: loopback EADDRNOTAVAIL");
        }
        Err(error) => panic!("IPv6 port-squat setup: {error}"),
    }
    let mut local = Local::start_port(tmp.path(), &selected, port);
    assert_ne!(local.host, old_host);
    assert!(
        local.secret != old_secret,
        "restart must rotate the Bearer capability"
    );
    let bearer = format!("Bearer {}", local.secret);
    let response = local
        .request_authority("GET", "/", &[&bearer], None, &old_host, None)
        .0;
    assert_eq!(decoded(response, 403)["error"], "InvalidHost");
    assert_eq!(
        decoded(
            local
                .request("GET", "/commands", &[&format!("Bearer {old_secret}")], None)
                .0,
            401
        )["error"],
        "Unauthorized"
    );
    public_shell(&local, page, prompt);
    local.idle();
    let requests = peer.stop();
    assert_eq!(
        requests.len(),
        1,
        "local navigation/authentication duplicated inference"
    );
    let body = lh_testkit::body(&requests[0]);
    let users: Vec<_> = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .collect();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0]["content"], prompt);
}
