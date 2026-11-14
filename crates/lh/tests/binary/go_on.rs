//! Going on through the real owner's socket: a failed turn is asked again,
//! and the model reads no message it was not sent before.
use super::daemon::{self, Owner};
use lh_daemon::client::Connection;
use lh_session::{
    protocol::{Down, Event, Up},
    record::{Outcome, Record},
};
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
                Event::Fault(error) | Event::Refused { error, .. } => panic!("{error}"),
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
    let (mut owner, mut client) = Owner::start(root.path());
    let session = daemon::create(&mut client, false);
    let going = |key| Up::Continue {
        session: session.clone(),
        key,
    };

    let prompt = Up::Prompt {
        session: session.clone(),
        key: 1,
        text: "only-prompt".into(),
        load: Vec::new(),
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
        match daemon::next(&client) {
            Down::Event {
                event: Event::Refused { key, error, .. },
                ..
            } => {
                assert_eq!((key, error.as_str()), (3, "NothingToContinue"));
                break;
            }
            Down::Failed { error, .. } => panic!("{error}"),
            _ => {}
        }
    }

    drop(client);
    owner.stop(libc::SIGTERM);
}

/// What a flow does with a provider that failed: the same command until it
/// ends well, and the model reads its one prompt once.
#[test]
fn run_goes_on_with_a_failed_turn_and_prints_its_answer() {
    use crate::command::output;
    use lh_testkit::{config, sh, succeeded, write};
    use serde_json::json;

    let root = tempdir();
    let peer = Peer::start(vec![REFUSAL.to_vec(), response(&chat(None))]);
    write(
        &root.path().join("config.json"),
        config(json!({
            "endpoint": peer.url, "model": "m", "wire": "chat_completions", "shell": sh()
        })),
    );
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
