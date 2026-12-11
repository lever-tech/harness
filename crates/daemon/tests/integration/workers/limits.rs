//! What a provider says of its plan's rate windows, through the real request
//! worker: only the declared headers are kept, and a view is told them only
//! while the session still runs at that provider.
use super::*;
use std::io::Write;

/// A provider that answers one chat with `headers` and a finished reply.
fn peer(headers: &str) -> Peer {
    let headers = headers.to_owned();

    Peer::serve(1, move |_, stream| {
        let body = chat(None);
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n{headers}\r\n{body}",
            body.len()
        );
    })
}

/// Two windows, one with the reset the provider reports and one without.
fn declared() -> Value {
    json!({"model": {"provider": {"limits": {"headers": [
        {"label": "5h", "used": "x-primary-used-percent", "scale": "percent",
         "reset": {"header": "x-primary-reset-at", "form": "epoch"}},
        {"label": "7d", "used": "x-secondary-used-percent", "scale": "percent"}
    ]}}}})
}

#[test]
fn only_the_declared_headers_are_kept_and_a_view_is_told_them() {
    // An hour after the test clock's wall time.
    let reset = 1_700_000_000u64 + 3600;
    let peer = peer(&format!(
        "x-primary-used-percent: 37\r\nx-primary-reset-at: {reset}\r\nx-secondary-used-percent: 12\r\nx-undeclared: secret\r\n"
    ));
    let mut session = Session::configured(&peer.url, "chat_completions", declared());
    let (view, events) = mpsc::sync_channel(64);
    session.deliver(Mail::Subscribe {
        after: None,
        view: view.into(),
    });
    session.request(1);
    // The reading is the first word of the exchange: what is kept of the
    // response is read before its reply is.
    let mail = session.receive();
    let Mail::Limits { endpoint, reading } = mail else {
        panic!("the reading came first");
    };
    assert_eq!(endpoint, peer.url);
    let wall = session.clock.wall_ms();

    assert_eq!(reading.line(wall).as_deref(), Some("5h 37% · 7d 12%"));
    // Nothing else of the response is in it.
    let kept = serde_json::to_string(&reading).unwrap();
    assert!(!kept.contains("secret"), "{kept}");

    // A view hears it as the runtime changes.
    session.deliver(Mail::Limits { endpoint, reading });
    session.deliver(Mail::Retire);
    // The last runtime a view was told, among what it has not read yet.
    let shown = |events: &Receiver<Event>| {
        events
            .try_iter()
            .filter_map(|event| match event {
                Event::Status { runtime, .. } => Some(runtime.limits),
                _ => None,
            })
            .last()
    };
    let limits = shown(&events).flatten().expect("the view was told");

    assert_eq!(limits.line(wall).as_deref(), Some("5h 37% · 7d 12%"));
    assert_eq!(limits.level(wall), None);

    // The provider of the session changed: what the last one said is not
    // shown as if this one had.
    let reading = Box::new(limits);
    session.deliver(Mail::Limits {
        endpoint: "https://elsewhere.invalid/x".into(),
        reading,
    });
    session.deliver(Mail::Retire);
    assert!(
        shown(&events).is_some_and(|limits| limits.is_none()),
        "a reading of another provider"
    );
    peer.finish();
}

#[test]
fn a_provider_whose_record_declares_no_limits_says_nothing_at_all() {
    let peer = peer("x-primary-used-percent: 37\r\n");
    let mut session = Session::configured(&peer.url, "chat_completions", json!({}));
    session.request(1);
    // The reply itself, and no reading before it: a provider that declares
    // no limits is never asked what its headers hold.
    let mail = session.receive();

    assert!(!matches!(mail, Mail::Limits { .. }), "a reading was kept");
    peer.finish();
}
