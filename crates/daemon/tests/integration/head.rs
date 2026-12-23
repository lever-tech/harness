//! What a subscription's head says of a prompt its own connection sent after
//! it: a client that subscribes and prompts at once -- as `lh run` does --
//! reads records from the head on, and everything below it is never sent.
use super::common::*;
use lh_client::protocol::{Down, Event, Up, VERSION};
use lh_client::record::Record;
use lh_core::time::Moment;
use lh_daemon::{
    connection::{Connection, House},
    journal::Journal,
    registry::{Post, Registry},
};
use lh_host::clock::Clock;
use std::{
    sync::mpsc::{Receiver, channel},
    thread,
    time::Duration,
};

const WAIT: Duration = Duration::from_secs(20);

fn heard(down: &Receiver<Down>) -> Down {
    down.recv_timeout(WAIT).expect("an answer from the owner")
}

/// The head of a subscription and the record naming the prompt sent after it
/// on the same connection: the record is never below the head, or a client
/// that subscribes and prompts at once would never hear of its own prompt.
#[test]
fn a_head_never_passes_the_prompt_its_own_connection_sent() {
    for _ in 0..40 {
        let dir = Dir::new();
        let root = dir.0.path().join("sessions");
        lh_host::file::create_dir(&root).unwrap();

        let (registry, posts) = Registry::new(root, Threads, 8);
        let inbox = registry.inbox();
        let owner = thread::spawn(move || registry.run(posts, || Moment::from_millis(0)));

        let journal = Journal::open(&dir.0, Clock::test(None));
        let house = House::new(String::new(), journal);
        let (send, down) = channel();
        let mut connection = Connection::new(inbox.clone(), house, send.into());
        connection.take(Up::Hello {
            attended: false,
            version: VERSION,
            client: CLIENT.into(),
            build: String::new(),
        });
        assert!(matches!(heard(&down), Down::Hello { .. }));

        // A session of this owner, made through the registry.
        let (reply, made) = channel();
        let post = Post::Create {
            tree: None,
            directory: None,
            id: None,
            profile: "default".into(),
            shells: Vec::new(),
            model: None,
            effort: None,
            archived: false,
            reply: reply.into(),
        };
        inbox.send(post).ok().unwrap();
        let session = made.recv_timeout(WAIT).expect("a session").unwrap();

        // What `lh run` sends: the subscription, then the prompt, in one
        // burst on the connection it keeps.
        connection.take(Up::Subscribe {
            session: session.clone(),
            after: None,
        });
        connection.take(Up::Prompt {
            tag: 2,
            session: session.clone(),
            key: 1,
            text: "go".into(),
            load: Vec::new(),
            files: Vec::new(),
        });

        // The head first, as the stream sends it, then every record after it.
        let mut head = None;
        let mut named = None;
        while head.is_none() || named.is_none() {
            let Down::Event { event, .. } = heard(&down) else {
                continue;
            };
            match event {
                Event::Head { next, .. } => head = Some(next),
                Event::Record { seq, record } if matches!(&*record, Record::Input(input) if input.client == CLIENT) =>
                {
                    named = Some(seq);
                }
                _ => {}
            }
        }

        let (head, named) = (head.unwrap(), named.unwrap());
        assert!(
            named >= head,
            "the head passed the prompt it was sent after: head {head}, prompt {named}"
        );

        // The owner is done with it: its actors are closed and its thread
        // ends, so the next one of these starts a session of its own.
        drop(connection);
        inbox.send(Post::Close).ok().unwrap();
        owner.join().expect("the owner ended");
    }
}
