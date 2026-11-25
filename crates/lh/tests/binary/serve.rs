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
