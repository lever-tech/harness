//! Rewind through the real owner's socket, including its sender-only busy refusal.
use super::daemon::{self, Owner};
use lh_daemon::client::{self, Connection};
use lh_session::{
    protocol::{Down, Event, Up},
    record::{Outcome, Record, Seq},
};
use lh_testkit::{HANG, Peer, body, chat, response, tempdir};
use std::{io::Write, sync::mpsc};

/// Sends a distinct prompt and waits for its durable end, retaining its address.
fn turn(connection: &mut Connection, session: &str, key: u64, text: &str) -> Seq {
    connection
        .send(&Up::Prompt {
            session: session.into(),
            key,
            text: text.into(),
            load: Vec::new(),
        })
        .unwrap();
    completed(connection, session)
}

fn completed(connection: &Connection, session: &str) -> Seq {
    loop {
        match daemon::next(connection) {
            Down::Event { session: of, event } if of == session => match event {
                Event::Record { seq, record } => {
                    if let Record::Done(done) = record.as_ref() {
                        assert_eq!(done.outcome, Outcome::Completed, "{done:?}");
                        return seq;
                    }
                }
                Event::Fault(error) | Event::Refused { error, .. } => panic!("{error}"),
                _ => {}
            },
            Down::Failed { error, .. } => panic!("{error}"),
            _ => {}
        }
    }
}

#[test]
fn socket_rewind_restores_context_and_a_busy_rewind_is_refused_only_to_its_sender() {
    let (started, arrived) = mpsc::channel();
    let (release, waiting) = mpsc::channel();
    let provider = Peer::serve(3, move |index, stream| {
        if index == 2 {
            started.send(()).unwrap();
            waiting.recv_timeout(HANG).unwrap();
        }
        let text = ["first-reply", "second-reply", "third-reply"][index];
        stream
            .write_all(&response(&chat(None).replace("finished", text)))
            .unwrap();
    });
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (mut owner, mut first) = Owner::start(root.path());
    let session = daemon::create(&mut first, false);
    let before_second = turn(&mut first, &session, 1, "first-prompt");
    turn(&mut first, &session, 2, "second-prompt");

    first
        .send(&Up::Rewind {
            session: session.clone(),
            key: 3,
            to: before_second,
        })
        .unwrap();
    loop {
        match daemon::next(&first) {
            Down::Event {
                event: Event::Record { record, .. },
                ..
            } if matches!(record.as_ref(), Record::Rewind { to } if *to == before_second) => break,
            Down::Event {
                event: Event::Refused { error, .. } | Event::Fault(error),
                ..
            } => panic!("{error}"),
            Down::Failed { error, .. } => panic!("{error}"),
            _ => {}
        }
    }

    let mut second = client::open(&owner.state.join("daemon.sock"), false).unwrap();
    second
        .send(&Up::Subscribe {
            session: session.clone(),
        })
        .unwrap();
    assert!(matches!(
        daemon::next(&second),
        Down::Event {
            event: Event::Head { .. },
            ..
        }
    ));
    first
        .send(&Up::Prompt {
            session: session.clone(),
            key: 4,
            text: "third-prompt".into(),
            load: Vec::new(),
        })
        .unwrap();
    arrived.recv_timeout(HANG).unwrap();

    second
        .send(&Up::Rewind {
            session: session.clone(),
            key: 7,
            to: before_second,
        })
        .unwrap();
    loop {
        match daemon::next(&second) {
            Down::Event {
                session: of,
                event: Event::Refused { client, key, error },
            } => {
                assert_eq!(of, session);
                assert_eq!(client, second.identity());
                assert_eq!(key, 7);
                assert_eq!(error, "SessionBusy");
                break;
            }
            Down::Event {
                event: Event::Fault(error),
                ..
            } => panic!("{error}"),
            Down::Failed { error, .. } => panic!("{error}"),
            _ => {}
        }
    }

    // A page is an event barrier, not a timeout asserting that nothing arrived.
    first
        .send(&Up::Read {
            session: session.clone(),
            tag: 9,
            from: 0,
            limit: 1,
        })
        .unwrap();
    loop {
        match daemon::next(&first) {
            Down::Page { tag: 9, .. } => break,
            Down::Event {
                event: Event::Refused { .. },
                ..
            } => panic!("another client's refusal leaked"),
            Down::Failed { error, .. } => panic!("{error}"),
            _ => {}
        }
    }
    release.send(()).unwrap();
    completed(&first, &session);
    drop(first);
    drop(second);
    owner.stop(libc::SIGTERM);

    let requests = provider.finish();
    assert_eq!(requests.len(), 3);
    let third = body(&requests[2]);
    let messages = third["messages"].as_array().unwrap();
    let content: Vec<_> = messages
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert!(content.contains(&"first-prompt"), "{third}");
    assert!(content.contains(&"first-reply"), "{third}");
    assert!(content.contains(&"third-prompt"), "{third}");
    assert!(!third.to_string().contains("second-prompt"), "{third}");
    assert!(!third.to_string().contains("second-reply"), "{third}");
}
