//! Independent terminals share queued input and cancellation, never execution.
use super::*;
use lh_session::record::Outcome;

fn subscribe(connection: &mut lh_daemon::client::Connection, session: &str) {
    connection
        .send(&Up::Subscribe {
            session: session.into(),
        })
        .unwrap();
    assert!(matches!(
        daemon::next(connection),
        Down::Event {
            event: Event::Head { .. },
            ..
        }
    ));
}

fn ended(connection: &lh_daemon::client::Connection, expected: Outcome, count: usize) {
    let mut done = 0;
    while done < count {
        match daemon::next(connection) {
            Down::Event {
                event: Event::Record { record, .. },
                ..
            } => {
                if let Record::Done(record) = record.as_ref() {
                    assert_eq!(record.outcome, expected);
                    done += 1;
                }
            }
            Down::Event {
                event: Event::Fault(error),
                ..
            } => panic!("{error}"),
            _ => {}
        }
    }
}

fn users(records: &[Record]) -> Vec<&str> {
    records
        .iter()
        .filter_map(|record| match record {
            Record::Message { message, .. }
                if message.role == lh_core::conversation::Role::User =>
            {
                message.content.as_deref()
            }
            _ => None,
        })
        .collect()
}

#[test]
fn another_view_queues_input_and_accepted_work_finishes_with_no_views() {
    let (started, arrived) = mpsc::channel();
    let (release, waiting) = mpsc::channel();
    let provider = Peer::serve(2, move |n, stream| {
        started.send(n).unwrap();
        waiting.recv_timeout(HANG).unwrap();
        let text = ["first shared response", "queued shared response"][n];
        stream
            .write_all(&response(&chat(None).replace("finished", text)))
            .unwrap();
    });
    let root = fixture(&provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    let mut a = Pty::attach(root.path(), &owner.state, None);
    let session = a.session(&owner.state);
    subscribe(&mut connection, &session);
    a.send(b"initial shared prompt\r");
    a.until("first request", |_| arrived.try_recv() == Ok(0));
    let mut b = Pty::attach(root.path(), &owner.state, Some(&session));
    b.session(&owner.state);
    let queued = "queued from B\nsecond line kept exactly";
    b.send(format!("\x1b[200~{queued}\x1b[201~\r").as_bytes());
    b.until("durable queued input", |_| {
        journal(&owner.state, &session)
            .iter()
            .any(|r| matches!(r, Record::Input(input) if input.text == queued))
    });
    assert_eq!(
        users(&journal(&owner.state, &session)),
        ["initial shared prompt"]
    );
    release.send(()).unwrap();
    a.until("second request", |a| {
        b.read();
        a.read();
        arrived.try_recv() == Ok(1)
    });
    a.quit();
    b.quit();
    release.send(()).unwrap();
    ended(&connection, Outcome::Completed, 1);

    let records = journal(&owner.state, &session);
    assert_eq!(users(&records), ["initial shared prompt", queued]);
    let mut c = Pty::attach(root.path(), &owner.state, Some(&session));
    c.shown("queued shared response");
    c.quit();
    drop(connection);
    owner.stop(libc::SIGTERM);
    let requests = provider.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        lh_testkit::body(&requests[1])["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        queued
    );
}

#[test]
fn another_view_explicitly_cancels_the_same_provider_request() {
    let (started, arrived) = mpsc::channel();
    let provider = Peer::serve(1, move |_, stream| {
        started.send(()).unwrap();
        stream.set_read_timeout(Some(HANG)).unwrap();
        assert_eq!(
            stream.read(&mut [0]).unwrap(),
            0,
            "cancellation closes the actual request"
        );
    });
    let root = fixture(&provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    let mut a = Pty::attach(root.path(), &owner.state, None);
    let session = a.session(&owner.state);
    subscribe(&mut connection, &session);
    a.send(b"cancel this exact request\r");
    a.until("provider request", |_| arrived.try_recv().is_ok());
    let mut b = Pty::attach(root.path(), &owner.state, Some(&session));
    b.session(&owner.state);
    b.send(b"\x03");
    // A terminal nobody reads takes nothing more, and its client waits for
    // it: the one typed in is read until its key has done its work.
    b.until("the cancelled turn", |_| turns(&owner.state, &session) == 1);
    ended(&connection, Outcome::Cancelled, 1);
    a.shown("cancelled");
    b.shown("cancelled");
    assert_eq!(
        users(&journal(&owner.state, &session)),
        ["cancel this exact request"]
    );
    a.quit();
    b.quit();
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn direct_multiline_child_input_is_delivered_once_before_the_parent_wait_finishes() {
    let calls = json!([
        {"index":0,"id":"send","type":"function","function":{"name":"agent","arguments":json!({"name":"w","profile":"worker","prompt":"initial delegated child prompt"}).to_string()}},
        {"index":1,"id":"wait","type":"function","function":{"name":"agent","arguments":json!({"wait":["w"]}).to_string()}}
    ]);
    let lead = Peer::start(vec![response(&chat(Some(calls))), response(&chat(None))]);
    let (started, arrived) = mpsc::channel();
    let (release, waiting) = mpsc::channel();
    let worker = Peer::serve(2, move |n, stream| {
        started.send(n).unwrap();
        waiting.recv_timeout(HANG).unwrap();
        let text = [
            "child reply before queued intervention",
            "child handled the complete multiline intervention",
        ][n];
        stream
            .write_all(&response(&chat(None).replace("finished", text)))
            .unwrap();
    });
    let root = fixture(&lead);
    let path = root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    config["default"] = json!("fixture");
    config["profiles"]["worker"] = config["profiles"]["fixture"].clone();
    config["profiles"]["worker"]["endpoint"] = json!(worker.url);
    config["profiles"]["fixture"]["agents"] = json!(["worker"]);
    config["policy"] = json!({"agent":"allow"});
    write(&path, config);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut a = Pty::attach(root.path(), &owner.state, None);
    let session = a.session(&owner.state);
    a.send(b"delegate and wait\r");
    a.until("first child request", |_| arrived.try_recv() == Ok(0));
    let child = format!("{session}/w");
    let mut b = Pty::attach(root.path(), &owner.state, Some(&child));
    b.shown("initial delegated child prompt");
    let queued = "user intervention first line\nsecond line must stay exact";
    b.send(format!("\x1b[200~{queued}\x1b[201~\r").as_bytes());
    b.until("queued intervention", |_| {
        journal(&owner.state, &child)
            .iter()
            .any(|r| matches!(r, Record::Input(input) if input.text == queued))
    });
    b.quit();
    release.send(()).unwrap();
    a.until("second child request", |_| arrived.try_recv() == Ok(1));
    assert_eq!(
        users(&journal(&owner.state, &child)),
        ["initial delegated child prompt", queued]
    );
    assert_eq!(turns(&owner.state, &session), 0);
    release.send(()).unwrap();
    a.finished(&owner.state, &session, 1);
    a.quit();
    assert_eq!(turns(&owner.state, &child), 1);
    owner.stop(libc::SIGTERM);
    let requests = lead.finish();
    let waited = lh_testkit::body(&requests[1]).to_string();
    assert!(
        waited.contains("child handled the complete multiline intervention"),
        "{waited}"
    );
    let requests = worker.finish();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        lh_testkit::body(&requests[1])["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["content"],
        queued
    );
}
