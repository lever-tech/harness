mod support;
use harness::{
    cancel::Flag,
    http::{Client, Exchange, Request},
};
use std::{
    net::TcpListener,
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};
use support::{Peer, response};

#[test]
fn exact_body_headers_no_redirects_and_truncation() {
    for (reply,expected) in [(response("answer"),None),(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),Some("HttpStatus")),(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort".to_vec(),Some("TransportFailed"))]{
        let peer=Peer::start(vec![reply]);let client=Client::new(None,false).unwrap();let mut exchange=Exchange::default();
        let result=client.collect(&peer.url,Request{body:b"\x00binary\xff".to_vec(),headers:&[("authorization".into(),"Bearer synthetic".into())],..Request::default()},&Flag::new(false),&mut exchange);
        if let Some(error)=expected{assert_eq!(result.unwrap_err().name(),error);}else{assert_eq!(result.unwrap(),b"answer");}
        let requests=peer.finish();assert_eq!(requests[0].body,b"\x00binary\xff");assert!(requests[0].head.contains("Bearer synthetic"));assert!(requests[0].head.contains("harness/0.0.0"));
    }
}
#[test]
fn response_and_consumer_limits_stop_exchange() {
    let peer = Peer::start(vec![response("too much")]);
    let client = Client::new(None, false).unwrap();
    assert_eq!(
        client
            .collect(
                &peer.url,
                Request {
                    response_limit: 2,
                    ..Request::default()
                },
                &Flag::new(false),
                &mut Exchange::default()
            )
            .unwrap_err()
            .name(),
        "ResponseLimit"
    );
    peer.finish();
    let peer = Peer::start(vec![response("answer")]);
    assert_eq!(
        client
            .transfer(
                &peer.url,
                Request::default(),
                &Flag::new(false),
                &mut Exchange::default(),
                &mut |_| Err(harness::error::Error::new("ConsumerFailure"))
            )
            .unwrap_err()
            .name(),
        "ConsumerFailure"
    );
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
                support::read_request(&mut stream);
                if cancelled {
                    flag.store(true, Ordering::Relaxed);
                }
                thread::sleep(Duration::from_millis(100));
            });
            let client = Client::new(None, false).unwrap();
            let error = client
                .collect(
                    &url,
                    Request {
                        timeout_ms: if cancelled { 1000 } else { 30 },
                        ..Request::default()
                    },
                    flag,
                    &mut Exchange::default(),
                )
                .unwrap_err();
            assert_eq!(
                error.name(),
                if cancelled {
                    "Canceled"
                } else {
                    "RequestTimeout"
                }
            );
        });
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
