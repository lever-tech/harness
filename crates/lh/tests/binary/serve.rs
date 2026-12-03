//! The real HTTP bridge, with a page only in builds that bundle one.
use super::daemon::{self, Owner};
use lh_session::protocol::VERSION;
use lh_testkit::{Peer, tempdir};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    process::Stdio,
};

/// One request to `address`, and the whole answer: its head and its body.
fn asked(address: &str, request: &str) -> String {
    let mut peer = TcpStream::connect(address).unwrap();
    let mut answer = Vec::new();

    write!(peer, "{request}").unwrap();
    peer.shutdown(std::net::Shutdown::Write).unwrap();
    peer.read_to_end(&mut answer).unwrap();

    String::from_utf8_lossy(&answer).into_owned()
}

#[test]
fn serve_confines_routes_and_joins_a_stream_to_the_daemon() {
    let provider = Peer::start(Vec::new());
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (_owner, connection) = Owner::start(root.path());
    drop(connection);

    let mut command = crate::lh(root.path());
    command
        .args(["serve", "--state-dir", "daemon", "--listen", "127.0.0.1:0"])
        .stdout(Stdio::piped());
    let mut serve = crate::forked(&mut command);

    // It says what to open: a port of this machine, and a key.
    let mut said = String::new();
    let mut out = BufReader::new(serve.stdout.take().unwrap());
    out.read_line(&mut said).unwrap();

    let rest = said.trim().strip_prefix("http://").unwrap();
    let (address, key) = rest.trim_end_matches('/').split_once('/').unwrap();
    assert!(
        address.starts_with("127.0.0.1:") && key.len() >= 32,
        "{said}"
    );

    let get = |path: &str| asked(address, &format!("GET {path} HTTP/1.1\r\nhost: x\r\n\r\n"));

    let root = get(&format!("/{key}/"));
    assert!(root.contains("cache-control: no-store"));

    #[cfg(not(feature = "web"))]
    {
        assert!(root.starts_with("HTTP/1.1 404 "));
        assert!(root.contains("content-type: text/plain; charset=utf-8"));
        assert!(root.ends_with("\r\n\r\nno web client is served"));
    }

    #[cfg(feature = "web")]
    {
        assert!(root.starts_with("HTTP/1.1 200 "));
        assert!(root.contains("content-type: text/html; charset=utf-8"));
        assert!(root.contains("frame-ancestors 'none'\r\n"));
    }

    let bare = get(&format!("/{key}"));
    assert!(
        bare.starts_with("HTTP/1.1 307 Temporary Redirect\r\n"),
        "{bare}"
    );
    assert!(bare.contains(&format!("location: /{key}/\r\n")), "{bare}");
    assert!(bare.contains("cache-control: no-store\r\n"), "{bare}");

    // Non-GET/HEAD on the bare prefix is not redirected.
    let post_bare = asked(
        address,
        &format!("POST /{key} HTTP/1.1\r\nhost: x\r\ncontent-length: 0\r\n\r\n"),
    );
    assert!(post_bare.starts_with("HTTP/1.1 404 "), "{post_bare}");

    // Duplicate Content-Length is rejected before any handler runs.
    let dup = asked(
        address,
        &format!("POST /{key}/up/one HTTP/1.1\r\ncontent-length: 1\r\ncontent-length: 1\r\n\r\na"),
    );
    assert!(dup.is_empty(), "duplicate Content-Length must close: {dup}");

    for path in [
        "/",
        "/lh.js",
        "/lh.wasm",
        "/web.wasm",
        "/web.mjs",
        "/wrong/",
        &format!("/{key}/lh.js"),
        &format!("/{key}/lh.wasm"),
        &format!("/{key}/%2e%2e/web.wasm"),
        &format!("/{key}/up/a"),
    ] {
        let answer = get(path);

        assert!(answer.starts_with("HTTP/1.1 404 "), "{path}");
        assert!(answer.ends_with("\r\n\r\nnothing here"), "{path}");
    }

    // A stream is a connection to the daemon: what is sent up to its name
    // reaches the daemon, and each line the daemon says is an event.
    let mut down = TcpStream::connect(address).unwrap();
    write!(down, "GET /{key}/down/one HTTP/1.1\r\n\r\n").unwrap();
    let mut events = BufReader::new(down);

    let mut line = String::new();
    while line != "\r\n" {
        line.clear();
        events.read_line(&mut line).unwrap();
        assert!(!line.is_empty(), "the head of the stream is cut");
    }

    let hello = format!(
        r#"{{"type":"hello","version":{VERSION},"client":"00000000000000a1","attended":true}}"#
    );
    let post = |name: &str, body: &str| {
        let length = body.len();

        asked(
            address,
            &format!("POST /{key}/up/{name} HTTP/1.1\r\ncontent-length: {length}\r\n\r\n{body}"),
        )
    };
    // A page of another site cannot send, nor open a stream.
    let other = format!(
        "POST /{key}/up/one HTTP/1.1\r\nsec-fetch-site: cross-site\r\ncontent-length: 0\r\n\r\n"
    );
    assert!(asked(address, &other).starts_with("HTTP/1.1 403 "));
    let other = format!("GET /{key}/down/x HTTP/1.1\r\nhost: a\r\norigin: http://b\r\n\r\n");
    assert!(asked(address, &other).starts_with("HTTP/1.1 403 "));

    assert!(post("one", &hello).starts_with("HTTP/1.1 204 "));
    assert!(post("two", &hello).starts_with("HTTP/1.1 410 "));

    line.clear();
    events.read_line(&mut line).unwrap();
    let payload = line.strip_prefix("data: ").unwrap().trim_end();
    let hello: serde_json::Value = serde_json::from_str(payload).unwrap();
    assert_eq!(hello["type"], "hello");
    assert_eq!(hello["version"], VERSION);
    assert!(
        hello["config"]
            .as_str()
            .is_some_and(|c| c.ends_with("config.json"))
    );

    line.clear();
    events.read_line(&mut line).unwrap();
    assert_eq!(line, "\n", "the SSE event must end with a blank line");

    serve.kill().unwrap();
    serve.wait().unwrap();
}

/// The code a server drew, as the terminal would have shown it: the last
/// part of the one line of its own that names a pairing address.
fn code_drawn(stderr: &mut impl BufRead) -> (String, String) {
    let mut line = String::new();

    while stderr.read_line(&mut line).unwrap() > 0 {
        if let Some(url) = line.split_whitespace().find(|word| word.contains("/pair/")) {
            let code = url.rsplit('/').next().unwrap().to_owned();

            return (url.to_owned(), code);
        }
        line.clear();
    }

    panic!("no pairing address was drawn");
}

#[test]
fn serve_pairs_a_device_by_a_code_and_keeps_its_grant_in_a_file() {
    let provider = Peer::start(Vec::new());
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (_owner, connection) = Owner::start(root.path());
    drop(connection);

    let mut command = crate::lh(root.path());
    command
        .args([
            "serve",
            "--state-dir",
            "daemon",
            "--listen",
            "127.0.0.1:0",
            "--public-url",
            "https://lh.example.test/",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut serve = crate::forked(&mut command);

    let mut said = String::new();
    BufReader::new(serve.stdout.take().unwrap())
        .read_line(&mut said)
        .unwrap();

    let rest = said.trim().strip_prefix("http://").unwrap();
    let (address, key) = rest.trim_end_matches('/').split_once('/').unwrap();
    let (url, code) = code_drawn(&mut BufReader::new(serve.stderr.take().unwrap()));

    assert!(url.starts_with("https://lh.example.test/pair/"), "{url}");
    assert_eq!(code.len(), 22, "{code}");

    let ask = |request: &str| asked(address, request);

    // Nothing of the server's is a stranger's.
    let bare = ask("GET / HTTP/1.1\r\nhost: lh.example.test\r\n\r\n");
    assert!(bare.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{bare}");
    assert!(!bare.contains("www-authenticate"), "{bare}");

    // A browser scans the code and is given a cookie for the page.
    let pair = ask(&format!(
        "GET /pair/{code} HTTP/1.1\r\nhost: lh.example.test\r\naccept: text/html\r\n\r\n"
    ));
    assert!(pair.starts_with("HTTP/1.1 302 Found\r\n"), "{pair}");
    assert!(pair.contains("location: /\r\n"), "{pair}");
    assert!(
        pair.contains("; Path=/; HttpOnly; SameSite=Strict; Max-Age=15552000; Secure"),
        "{pair}"
    );
    assert!(pair.contains("cache-control: no-store\r\n"), "{pair}");

    let cookie = pair
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: lh_device="))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    // The grant is in the state directory, a line a person can remove.
    let creds = std::fs::read_to_string(root.path().join("daemon/serve.creds")).unwrap();
    let (id, secret) = cookie.split_once('.').unwrap();
    assert!(
        creds.contains(&format!("{id} {secret} browser\n")),
        "{creds}"
    );

    // The code is spent by that one scan.
    let again = ask(&format!("GET /pair/{code} HTTP/1.1\r\nhost: h\r\n\r\n"));
    assert!(again.starts_with("HTTP/1.1 404 Not Found\r\n"), "{again}");

    // The cookie opens the page, and the page's settings.
    let page = ask(&format!(
        "GET / HTTP/1.1\r\nhost: lh.example.test\r\ncookie: lh_device={cookie}\r\n\r\n"
    ));
    assert!(!page.starts_with("HTTP/1.1 401 "), "{page}");

    let prefs = ask(&format!(
        "GET /api/preferences HTTP/1.1\r\nhost: lh.example.test\r\ncookie: lh_device={cookie}\r\n\r\n"
    ));
    assert!(prefs.starts_with("HTTP/1.1 200 OK\r\n"), "{prefs}");
    assert!(prefs.contains("application/json"), "{prefs}");
    assert!(prefs.contains("\"title\":\"name\""), "{prefs}");

    // A change is one, and is in the state directory after it.
    let body = r#"{"set":{"ground":"clear"}}"#;
    let changed = ask(&format!(
        "PUT /api/preferences HTTP/1.1\r\nhost: lh.example.test\r\ncookie: lh_device={cookie}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    ));
    assert!(changed.starts_with("HTTP/1.1 200 OK\r\n"), "{changed}");
    assert!(changed.contains("\"ground\":\"clear\""), "{changed}");

    let saved = std::fs::read_to_string(root.path().join("daemon/web.json")).unwrap();
    assert!(saved.contains("\"ground\":\"clear\""), "{saved}");

    // The page's own module is served beside it, which is what a page that
    // imports it needs: an asset it names and the server does not have is a
    // page that does not boot.
    #[cfg(feature = "web")]
    {
        let module = ask(&format!("GET /{key}/link.mjs HTTP/1.1\r\nhost: h\r\n\r\n"));

        assert!(
            module
                .starts_with("HTTP/1.1 200 OK\r\ncontent-type: text/javascript; charset=utf-8\r\n"),
            "{module}"
        );
        assert!(module.contains("class Link"), "{module}");
    }

    // The key in the address goes on working beside a paired device, and the
    // page is under it too.
    let keyed = ask(&format!(
        "GET /{key}/api/preferences HTTP/1.1\r\nhost: h\r\n\r\n"
    ));
    assert!(keyed.starts_with("HTTP/1.1 200 OK\r\n"), "{keyed}");
    assert!(keyed.contains("\"ground\":\"clear\""), "{keyed}");

    // A device forgotten from outside is forgotten here: the file is read
    // again when it changes.
    std::fs::write(root.path().join("daemon/serve.creds"), "# nothing\n").unwrap();
    let forgotten = ask(&format!(
        "GET / HTTP/1.1\r\nhost: lh.example.test\r\ncookie: lh_device={cookie}\r\n\r\n"
    ));
    assert!(forgotten.starts_with("HTTP/1.1 401 "), "{forgotten}");

    serve.kill().unwrap();
    serve.wait().unwrap();
}
