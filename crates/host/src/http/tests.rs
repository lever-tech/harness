//! The existing HTTP client fixtures.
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
        assert!(requests[0].head.contains(&format!("lh/{VERSION}")));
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
    assert!(response.header("x-codex-turn-state").is_none());
    peer.finish();
    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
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

/// A POST whose work a repeat may do twice goes once: a reused connection
/// the server closed after it read the request fails the request, and no
/// second connection carries it again.
#[test]
fn a_post_that_left_on_a_reused_connection_is_not_sent_again() {
    use std::sync::{Arc, atomic::AtomicBool};

    let (listener, url) = listen("127.0.0.1");
    let over = Arc::new(AtomicBool::new(false));
    let server = thread::spawn({
        let over = over.clone();
        move || {
            let (mut first, _) = listener.accept().unwrap();
            first.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            read_request(&mut first);
            first.write_all(KEPT).unwrap();
            // The server has the whole request, and what it did with it
            // nobody here can tell.
            let taken = read_request(&mut first);
            drop(first);

            // A second connection is answered, so the request that went
            // again shows as one that did not fail.
            listener.set_nonblocking(true).unwrap();
            let mut again = None;
            lh_testkit::until(|| {
                again = listener.accept().ok();
                again.is_some() || over.load(Ordering::Acquire)
            });
            if let Some((mut second, _)) = again {
                second.set_nonblocking(false).unwrap();
                second.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
                read_request(&mut second);
                second.write_all(KEPT).unwrap();
                return (taken.body, true);
            }
            (taken.body, false)
        }
    });
    let (client, flag) = (client(), Flag::new(false));
    let post = |body: &'static [u8]| {
        client.post(
            &url,
            Request {
                body,
                ..timed(3000)
            },
            &flag,
        )
    };
    assert_eq!(post(b"one").unwrap().body().unwrap(), b"ok");
    let unanswered = post(b"two").map(|_| ());
    over.store(true, Ordering::Release);

    let (taken, again) = server.join().unwrap();
    assert_eq!(taken, b"two");
    assert!(!again, "it went again");
    assert_eq!(unanswered.unwrap_err().name(), Error::TRANSPORT_FAILED);
}

/// A request that may go twice does, once, when the reused connection it
/// left on gave no answer.
#[test]
fn a_reused_connection_dropped_on_send_recovers_once_on_a_fresh_connection() {
    let (listener, url) = listen("127.0.0.1");
    let server = thread::spawn(move || {
        // First request succeeds and stays keep-alive; then the server closes
        // on the second request without replying (the keep-alive race).
        let (mut first, _) = listener.accept().unwrap();
        first.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        read_request(&mut first);
        first.write_all(KEPT).unwrap();
        read_request(&mut first);
        drop(first);

        // Transparent retry arrives on a fresh connection and succeeds.
        let (mut second, _) = listener.accept().unwrap();
        second.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        let retried = read_request(&mut second);
        second.write_all(KEPT).unwrap();

        // Next request on a fresh connection (after clearing pool) fails without retry.
        let (mut third, _) = listener.accept().unwrap();
        third.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        read_request(&mut third);
        drop(third);

        listener.set_nonblocking(true).unwrap();
        let fourth = listener.accept().err().map(|error| error.kind());
        (retried.body, fourth)
    });
    let (client, flag) = (client(), Flag::new(false));
    let post = |body: &'static [u8]| {
        client.post_repeatable(
            &url,
            Request {
                body,
                ..timed(3000)
            },
            &flag,
        )
    };
    assert_eq!(post(b"one").unwrap().body().unwrap(), b"ok");
    assert_eq!(post(b"two").unwrap().body().unwrap(), b"ok");

    client.clear_pool();
    let error = post(b"three")
        .err()
        .expect("fresh connection does not retry");
    assert_eq!(error.name(), Error::TRANSPORT_FAILED);
    drop(client);

    let (body, fourth) = server.join().unwrap();
    assert_eq!(body, b"two");
    assert_eq!(
        fourth,
        Some(io::ErrorKind::WouldBlock),
        "no retry on fresh failure"
    );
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

#[test]
fn hung_tls_handshake_hits_the_connect_bound_not_the_idle_timeout() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let clock = Clock::test(None);
    let flag = Flag::new(false);
    let ca = Path::new(FIXTURES).join("ca.pem");
    let client = Client::new(Some(&ca), false, clock.clone()).unwrap();
    let tls = client.tls().unwrap();
    let url = Url::parse(&format!("https://localhost:{}/", address.port())).unwrap();
    let idle = Duration::from_secs(120);
    let open_end = clock.now() + CONNECT;

    thread::scope(|scope| {
        let clock = &clock;
        scope.spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            let mut hello = [0; 4096];
            assert!(socket.read(&mut hello).unwrap() > 0);
            // Advance the test clock by CONNECT (15s), well below idle (60s).
            clock.advance(CONNECT);
            until_closed(&mut socket, || {});
        });
        let error = client
            .open_addresses(
                &[address],
                &url,
                None,
                Some(&tls),
                (&flag, None),
                idle,
                open_end,
                None,
            )
            .err()
            .unwrap();
        assert_eq!(error.name(), "RequestTimeout");
    });
}

#[test]
fn tls_handshake_timeout_falls_back_to_the_next_address() {
    let silent = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let good = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addresses = [silent.local_addr().unwrap(), good.local_addr().unwrap()];
    let clock = Clock::test(None);
    let flag = Flag::new(false);
    let ca = Path::new(FIXTURES).join("ca.pem");
    let client = Client::new(Some(&ca), false, clock.clone()).unwrap();
    let tls = client.tls().unwrap();
    let url = Url::parse(&format!("https://localhost:{}/", addresses[1].port())).unwrap();
    let idle = Duration::from_secs(120);
    let open_end = clock.now() + CONNECT;
    let acceptor = super::tls_acceptor("server.pem");

    thread::scope(|scope| {
        let clock = &clock;
        scope.spawn(move || {
            let (mut socket, _) = silent.accept().unwrap();
            socket.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            let mut hello = [0; 4096];
            assert!(socket.read(&mut hello).unwrap() > 0);
            // Advance once past the first address's share (7.5s) while leaving
            // budget for the second address.
            clock.advance(Duration::from_secs(8));
            until_closed(&mut socket, || {});
        });
        scope.spawn(move || {
            let (socket, _) = good.accept().unwrap();
            socket.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            socket.set_write_timeout(Some(lh_testkit::HANG)).unwrap();
            let connection = rustls::ServerConnection::new(acceptor).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            stream.conn.complete_io(&mut stream.sock).unwrap();
            let _ = read_request(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
            stream.conn.send_close_notify();
            let _ = stream.conn.complete_io(&mut stream.sock);
        });
        let mut stream = client
            .open_addresses(
                &addresses,
                &url,
                None,
                Some(&tls),
                (&flag, None),
                idle,
                open_end,
                None,
            )
            .unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        assert!(reply.ends_with("\r\n\r\nok"), "{reply}");
    });
}

#[test]
fn untrusted_certificate_does_not_try_another_address() {
    let bad = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let fallback = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addresses = [bad.local_addr().unwrap(), fallback.local_addr().unwrap()];
    fallback.set_nonblocking(true).unwrap();

    let clock = Clock::test(None);
    let flag = Flag::new(false);
    let client = Client::new(None, false, clock.clone()).unwrap();
    let empty_tls = config(RootCertStore::empty()).unwrap();
    let url = Url::parse(&format!("https://localhost:{}/", addresses[0].port())).unwrap();
    let acceptor = super::tls_acceptor("server.pem");
    let open_end = clock.now() + CONNECT;

    thread::scope(|scope| {
        scope.spawn(move || {
            let (socket, _) = bad.accept().unwrap();
            socket.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
            let connection = rustls::ServerConnection::new(acceptor).unwrap();
            let mut stream = rustls::StreamOwned::new(connection, socket);
            let _ = stream.conn.complete_io(&mut stream.sock);
        });
        let error = client
            .open_addresses(
                &addresses,
                &url,
                None,
                Some(&empty_tls),
                (&flag, None),
                Duration::from_secs(30),
                open_end,
                None,
            )
            .err()
            .unwrap();
        assert_eq!(error.name(), "UntrustedCertificate");
    });

    assert_eq!(
        fallback.accept().err().map(|e| e.kind()),
        Some(io::ErrorKind::WouldBlock),
        "fallback address must not be contacted after a certificate error"
    );
}

#[test]
fn clear_pool_drops_idle_connections() {
    let (listener, url) = listen("127.0.0.1");
    let server = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        first.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        read_request(&mut first);
        first.write_all(KEPT).unwrap();

        let (mut second, _) = listener.accept().unwrap();
        second.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        let request = read_request(&mut second);
        second.write_all(KEPT).unwrap();

        let mut late = Vec::new();
        first.read_to_end(&mut late).unwrap();
        (request.body, late)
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
    assert_eq!(client.pool.lock().unwrap().len(), 1);

    client.clear_pool();
    assert!(client.pool.lock().unwrap().is_empty());

    assert_eq!(post(b"two"), b"ok");
    drop(client);

    let (body, late) = server.join().unwrap();
    assert_eq!(body, b"two");
    assert!(late.is_empty(), "bytes on the cleared pooled connection");
}

#[test]
fn response_header_lookup_is_case_insensitive_and_preserves_wire_order() {
    let raw = concat!(
        "HTTP/1.1 200 OK\r\n",
        "X-Custom: first\r\n",
        "x-custom: second\r\n",
        "Content-Type: text/plain\r\n",
        "Content-Length: 2\r\n\r\n",
        "ok"
    );
    let peer = Peer::start(vec![raw.as_bytes().to_vec()]);
    let (client, flag) = (client(), Flag::new(false));
    let response = client.post(&peer.url, Request::default(), &flag).unwrap();

    assert_eq!(response.header("X-CUSTOM"), Some(&b"first"[..]));
    assert_eq!(response.header("x-custom"), Some(&b"first"[..]));
    assert_eq!(response.header("content-type"), Some(&b"text/plain"[..]));
    assert_eq!(response.header("missing"), None);

    let all: Vec<&[u8]> = response.headers("X-Custom").collect();
    assert_eq!(all, vec![&b"first"[..], &b"second"[..]]);

    assert_eq!(response.body().unwrap(), b"ok");
    peer.finish();
}

#[test]
fn a_late_head_times_out_and_a_sleep_cuts_what_was_open() {
    let clock = Clock::test(None);
    let client = Client::new(None, false, clock.clone()).unwrap();
    let flag = Flag::new(false);
    let (listener, url) = listen("127.0.0.1");
    let late = Duration::from_secs(2);
    let stalled: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n";
    let mut kept = None;

    // Nothing comes for two seconds, past the one-second idle limit, or a
    // head comes at once and the body stalls, or the reply comes whole.
    for (sleep, sent, expected) in [
        (false, &b""[..], Some("RequestTimeout")),
        (true, b"", Some("Suspended")),
        (false, stalled, Some("RequestTimeout")),
        (false, KEPT, None),
    ] {
        thread::scope(|scope| {
            let peer = scope.spawn(|| {
                let (mut socket, _) = listener.accept().unwrap();
                socket.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
                read_request(&mut socket);
                if sleep {
                    clock.suspend(Duration::from_secs(20));
                }
                if sent.is_empty() {
                    clock.advance(late);
                }
                socket.write_all(sent).unwrap();
                if expected.is_some() {
                    until_closed(&mut socket, || clock.advance(late));
                }
                socket
            });
            let result = client
                .post(&url, timed(1_000), &flag)
                .and_then(Response::body);
            let error = result.err().map(|error| error.name().to_owned());
            assert_eq!(error.as_deref(), expected);
            kept = Some(peer.join().unwrap());
        });
    }

    // The probe goes where the last connection went.
    assert_eq!(client.peer(&url), listener.local_addr().ok());
    assert!(crate::network::reachable(client.peer(&url)));

    // What the last one pooled is not reused across a sleep.
    let pool = client.pool.lock().unwrap();
    clock.suspend(Duration::from_secs(10));
    assert!(pool[0].1.open(&clock));
    clock.suspend(Duration::from_millis(1));
    assert!(!pool[0].1.open(&clock));
    drop(kept);
}
