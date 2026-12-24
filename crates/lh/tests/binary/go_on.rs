//! Going on through the real owner's socket: a failed turn is asked again,
//! and the model reads no message it was not sent before.
use super::daemon::{self, Owner};
use lh_client::{
    protocol::{Down, Event, Up},
    record::{Outcome, Record},
};
use lh_daemon::client::Connection;
use lh_testkit::{Peer, body, chat, response, tempdir};
use std::io::Write;

const REFUSAL: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";

/// How the turn that runs ends.
fn ended(connection: &Connection, session: &str) -> Outcome {
    loop {
        match daemon::next(connection) {
            Down::Event { session: of, event } if of == session => match event {
                Event::Record { record, .. } => {
                    if let Record::Done(done) = record.as_ref() {
                        return done.outcome;
                    }
                }
                Event::Fault(error) => panic!("{error}"),
                _ => {}
            },
            Down::Failed { error, .. } => panic!("{error}"),
            _ => {}
        }
    }
}

#[test]
fn a_failed_turn_goes_on_over_the_socket_and_an_answer_has_nothing_to_go_on_with() {
    let provider = Peer::serve(2, |index, stream| {
        let reply = match index {
            0 => REFUSAL.to_vec(),
            _ => response(&chat(None)),
        };

        stream.write_all(&reply).unwrap();
    });
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (_owner, mut client) = Owner::start(root.path());
    let session = daemon::create(&mut client, false);
    let going = |key| Up::Continue {
        tag: key,
        session: session.clone(),
    };

    let prompt = Up::Prompt {
        tag: 1,
        session: session.clone(),
        key: 1,
        text: "only-prompt".into(),
        load: Vec::new(),
        files: Vec::new(),
    };
    client.send(&prompt).unwrap();
    assert_eq!(ended(&client, &session), Outcome::Failed);

    client.send(&going(2)).unwrap();
    assert_eq!(ended(&client, &session), Outcome::Completed);

    // The second request is the first again.
    let requests = provider.finish();
    let messages = |request: usize| body(&requests[request])["messages"].clone();
    assert_eq!(messages(0), messages(1));

    client.send(&going(3)).unwrap();
    loop {
        if let Down::Failed { tag, error } = daemon::next(&client) {
            assert_eq!((tag, error.code.as_str()), (3, "NothingToContinue"));
            break;
        }
    }

    drop(client);
}

/// What a flow does with a provider that failed: the same command until it
/// ends well, and the model reads its one prompt once.
#[test]
fn run_goes_on_with_a_failed_turn_and_prints_its_answer() {
    use crate::command::output;
    use lh_testkit::{default_shell, profile, sh, single, succeeded, write};

    let root = tempdir();
    let peer = Peer::start(vec![REFUSAL.to_vec(), response(&chat(None))]);
    let mut profile = profile("m", &peer.url);
    profile["shells"] = default_shell(sh());
    write(&root.path().join("config.json"), single(profile));
    let (owner, _connection) = Owner::start(root.path());
    let run = |words: &[&str]| {
        let mut command = crate::lh(root.path());

        command.args(["run", "--state-dir"]).arg(&owner.state);
        output(command.args(words))
    };

    let failed = run(&["--session", "new", "--prompt", "only-prompt", "--auto"]);
    assert!(!failed.status.success());
    let said = String::from_utf8(failed.stderr).unwrap();
    let session = said.lines().find_map(|line| line.strip_prefix("session "));
    let session = session.expect("the new session is named").to_owned();

    let went = run(&["--session", &session, "--continue"]);
    succeeded(&went);
    assert_eq!(String::from_utf8(went.stdout).unwrap(), "finished\n");

    let requests = peer.finish();
    assert_eq!(
        body(&requests[0])["messages"],
        body(&requests[1])["messages"]
    );

    // Nothing was begun that could go on.
    let none = run(&["--session", "new", "--continue"]);
    assert_eq!(none.status.code(), Some(2));
}

/// A refusal that says when the limit resets in its body alone, two hours
/// from where the test clock starts.
fn limited() -> Vec<u8> {
    let resets = lh_host::clock::Clock::test(None).wall().millis() / 1000 + 7200;
    let body = format!(r#"{{"error":{{"type":"usage_limit_reached","resets_at":{resets}}}}}"#);

    format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// The person says yes and leaves; the daemon is started anew before the
/// limit resets, and nobody asks it for the session.
#[test]
fn a_session_told_to_go_on_at_the_reset_does_so_in_a_daemon_started_since() {
    let (asked, came) = std::sync::mpsc::channel();
    let provider = Peer::serve(2, move |index, stream| {
        let reply = match index {
            0 => limited(),
            _ => response(&chat(None)),
        };

        stream.write_all(&reply).unwrap();
        asked.send(index).unwrap();
    });
    let root = tempdir();
    daemon::settings(root.path(), &provider);
    let (mut owner, mut client) = Owner::start(root.path());
    let session = daemon::create(&mut client, false);

    client
        .send(&Up::Prompt {
            tag: 1,
            session: session.clone(),
            key: 1,
            text: "only-prompt".into(),
            load: Vec::new(),
            files: Vec::new(),
        })
        .unwrap();
    assert_eq!(ended(&client, &session), Outcome::Failed);
    assert_eq!(came.recv_timeout(lh_testkit::HANG).unwrap(), 0);

    client
        .send(&Up::Resume {
            tag: 2,
            session: session.clone(),
            on: true,
        })
        .unwrap();
    loop {
        match daemon::next(&client) {
            Down::Done { tag: 2, .. } => break,
            Down::Failed { error, .. } => panic!("{error}"),
            _ => {}
        }
    }

    drop(client);
    owner.stop(libc::SIGTERM);
    let (_owner, client) = Owner::start(root.path());
    drop(client);

    lh_testkit::advance(root.path(), std::time::Duration::from_secs(7201));
    assert_eq!(came.recv_timeout(lh_testkit::HANG).unwrap(), 1);

    let requests = provider.finish();
    let messages = |request: usize| body(&requests[request])["messages"].clone();
    assert_eq!(messages(0), messages(1));
}
