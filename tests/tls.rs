use harness::{
    cancel::Flag,
    http::{Client, Exchange, Request},
};
use openssl::ssl::{SslAcceptor, SslFiletype, SslMethod};
use std::{
    io::{Read, Write},
    net::TcpListener,
    path::Path,
    thread,
    time::Duration,
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls");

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
        let result = client.collect(
            &format!("https://{host}:{port}/"),
            Request {
                method: "GET",
                timeout_ms: 3000,
                ..Request::default()
            },
            &Flag::new(false),
            &mut Exchange::default(),
        );
        assert_eq!(result.is_ok(), mode == "trusted", "{mode}");
        assert_eq!(
            peer.join().unwrap(),
            mode == "trusted",
            "HTTP bytes must not reach an untrusted peer"
        );
    }
}
