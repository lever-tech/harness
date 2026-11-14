//! The page and the daemon's lines over HTTP, through the real executable.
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
fn serve_gives_the_page_under_its_key_and_joins_a_stream_to_the_daemon() {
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

    // The page, its script and its module are under the key, and nothing
    // is anywhere else.
    let page = get(&format!("/{key}/"));
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    assert!(page.contains("cache-control: no-store") && page.contains("lh.js"));
    assert!(get(&format!("/{key}/lh.js")).contains("text/javascript"));
    assert!(get(&format!("/{key}/lh.wasm")).contains("application/wasm"));

    for path in [
        "/",
        "/lh.js",
        "/wrong/",
        &format!("/{key}"),
        &format!("/{key}/up/a"),
    ] {
        assert!(get(path).starts_with("HTTP/1.1 404 "), "{path}");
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
    assert_eq!(
        line,
        format!("data: {{\"type\":\"hello\",\"version\":{VERSION}}}\n")
    );

    serve.kill().unwrap();
    serve.wait().unwrap();
}
