use lh_core::{model::Effort, policy::Approval, record::InputOrigin, time::Moment};
use lh_daemon::{
    actor::{Mail, Sink},
    connection::{Connection, PAGE_RECORDS, SUBSCRIPTIONS},
    registry::{PARENT, Post, Registry},
};
use lh_session::{
    machine::Input,
    protocol::{Down, Event, Mirror, Up, VERSION, Want},
    record::Record,
};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, channel},
};

use super::common::*;

struct Stage {
    _dir: Dir,
    registry: Registry<Played>,
    posts: Receiver<Post>,
    connection: Connection,
    down: Receiver<Down>,
}

impl Stage {
    fn new() -> Self {
        let dir = Dir::new();
        let (registry, posts) = Registry::new(dir.0.path().to_owned(), Played::default(), 128);
        let (send, down) = channel();
        let connection = Connection::new(registry.inbox(), send.into());
        Self {
            _dir: dir,
            registry,
            posts,
            connection,
            down,
        }
    }

    fn take(&mut self, up: Up) {
        self.connection.take(up);
        while let Ok(post) = self.posts.try_recv() {
            assert!(self.registry.deliver(post, Moment::from_millis(0)));
        }
    }

    fn hello(&mut self) {
        self.take(Up::Hello {
            attended: false,
            version: VERSION,
            client: CLIENT.into(),
        });
        assert!(matches!(
            self.down.try_recv().unwrap(),
            Down::Hello { version: VERSION }
        ));
    }

    fn create(&mut self) -> String {
        self.take(Up::Create {
            auto: false,
            tag: 1,
            profile: "test".into(),
            directory: String::new(),
        });
        let Down::Created { tag: 1, session } = self.down.try_recv().unwrap() else {
            panic!("created")
        };
        session
    }

    fn subscriber(&mut self, session: &str) -> Sink<Event> {
        self.take(Up::Subscribe {
            session: session.into(),
        });
        let Mail::Subscribe(sink) = self.registry.host().mail[session].try_recv().unwrap() else {
            panic!("subscription")
        };
        sink
    }
}

#[test]
fn hello_is_first_and_agrees_on_version_and_client_identity() {
    for client in [
        PARENT,
        "",
        "aa",
        "00000000000000AA",
        "00000000000000ag",
        "00000000000000aaa",
    ] {
        let mut stage = Stage::new();
        stage.take(Up::Hello {
            attended: false,
            version: VERSION,
            client: client.into(),
        });
        assert!(matches!(
            stage.down.try_recv().unwrap(),
            Down::Hello { version: VERSION }
        ));
        assert!(stage.connection.is_closed());
        stage.take(Up::Create {
            auto: false,
            tag: 1,
            profile: "ignored".into(),
            directory: String::new(),
        });
        assert!(stage.registry.host().started.is_empty());
    }
    let mut stage = Stage::new();
    stage.take(Up::Hello {
        attended: false,
        version: VERSION + 1,
        client: CLIENT.into(),
    });
    assert!(matches!(
        stage.down.try_recv().unwrap(),
        Down::Hello { version: VERSION }
    ));
    assert!(stage.connection.is_closed());

    let mut stage = Stage::new();
    stage.take(Up::Watch);
    assert!(stage.connection.is_closed());
    assert!(stage.posts.try_recv().is_err());

    let mut stage = Stage::new();
    stage.hello();
    stage.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
    });
    assert!(stage.connection.is_closed());
}

#[test]
fn subscriptions_are_tagged_replaced_left_and_filtered_by_client() {
    let mut stage = Stage::new();
    stage.hello();
    let session = stage.create();
    let mut first = stage.subscriber(&session);
    let mut second = stage.subscriber(&session);
    assert!(!first.send(Event::Status(None)));
    assert!(second.send(Event::Refused {
        client: "another".into(),
        key: 3,
        error: "private".into()
    }));
    assert!(stage.down.try_recv().is_err());
    assert!(second.send(Event::Refused {
        client: CLIENT.into(),
        key: 4,
        error: "mine".into()
    }));
    assert!(
        matches!(stage.down.try_recv().unwrap(), Down::Event { session: id, event: Event::Refused { key: 4, .. } } if id == session)
    );
    stage.take(Up::Leave {
        session: session.clone(),
    });
    assert!(!second.send(Event::Status(None)));
    let mut third = stage.subscriber(&session);
    assert!(third.send(Event::Status(None)));
    drop(stage.connection);
    assert!(!third.send(Event::Status(None)));
}

#[test]
fn one_down_refusal_closes_every_subscription_and_future_action() {
    let (registry, posts) = channel();
    let available = Arc::new(AtomicBool::new(true));
    let flag = available.clone();
    let mut connection =
        Connection::new(registry, Sink::new(move |_| flag.load(Ordering::Acquire)));
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
    });
    let mut sinks = Vec::new();
    for session in ["first", "second"] {
        connection.take(Up::Subscribe {
            session: session.into(),
        });
        let Post::Mail {
            mail: Mail::Subscribe(sink),
            ..
        } = posts.try_recv().unwrap()
        else {
            panic!("subscription")
        };
        sinks.push(sink);
    }
    available.store(false, Ordering::Release);
    assert!(!sinks[0].send(Event::Status(None)));
    available.store(true, Ordering::Release);
    assert!(!sinks[1].send(Event::Status(None)));
    assert!(connection.is_closed());
    connection.take(Up::Watch);
    assert!(posts.try_recv().is_err());
}

#[test]
fn every_input_and_seen_goes_by_session_to_the_registry() {
    let mut stage = Stage::new();
    stage.hello();
    let session = stage.create();
    stage.take(Up::Prompt {
        session: session.clone(),
        key: 7,
        text: "hello".into(),
    });
    stage.take(Up::Compact {
        session: session.clone(),
        key: 8,
        focus: Some("focus".into()),
    });
    stage.take(Up::Withdraw {
        session: session.clone(),
        inputs: vec![7],
    });
    stage.take(Up::Stop {
        session: session.clone(),
    });
    stage.take(Up::Answer {
        session: session.clone(),
        call: "call".into(),
        approval: Approval::Deny,
        note: Some("not this".into()),
    });
    stage.take(Up::Rewind {
        session: session.clone(),
        key: 9,
        to: 4,
    });
    stage.take(Up::Set {
        session: session.clone(),
        key: 10,
        name: Some(String::new()),
        effort: Some(Effort::High),
    });
    stage.take(Up::Set {
        session: session.clone(),
        key: 11,
        name: Some("review".into()),
        effort: None,
    });
    let inputs: Vec<_> = stage.registry.host().mail[&session]
        .try_iter()
        .filter_map(|mail| match mail {
            Mail::Input(input) | Mail::Submit { input, .. } => Some(input),
            _ => None,
        })
        .collect();
    assert!(matches!(&inputs[0], Input::Prompt {
        attended: false, client, key: 7, text, origin: InputOrigin::View, grant: None } if client == CLIENT && text == "hello"));
    assert!(
        matches!(&inputs[1], Input::Compact { client, key: 8, focus: Some(focus) } if client == CLIENT && focus == "focus")
    );
    assert!(matches!(&inputs[2], Input::Withdraw { inputs } if inputs == &[7]));
    assert!(matches!(&inputs[3], Input::Stop));
    assert!(matches!(
        &inputs[4],
        Input::Answer { call, approval: Approval::Deny, note: Some(note) }
            if call == "call" && note == "not this"
    ));
    assert!(matches!(&inputs[5], Input::Rewind { client, key: 9, to: 4 } if client == CLIENT));

    // An empty name clears it; what is absent stays.
    let changes = [
        (10, Some(None), Some(Some(Effort::High))),
        (11, Some(Some("review")), None),
    ];
    for (input, (wanted, name, effort)) in inputs[6..].iter().zip(changes) {
        let Input::Settings {
            client,
            key,
            change,
        } = input
        else {
            panic!("a change of settings");
        };
        assert_eq!((client.as_str(), *key), (CLIENT, wanted));
        assert_eq!(change.name.as_ref().map(Option::as_deref), name);
        assert_eq!(change.effort, effort);
    }
    assert_eq!(inputs.len(), 8);
    stage.connection.take(Up::Seen {
        session: session.clone(),
        seq: 17,
    });
    assert!(matches!(stage.posts.try_recv().unwrap(), Post::Seen { id, seq: 17 } if id == session));
}

#[test]
fn reads_and_creation_reply_without_waiting_and_keep_their_tags() {
    let mut stage = Stage::new();
    stage.hello();
    let session = stage.create();
    stage.take(Up::Read {
        tag: 2,
        session: session.clone(),
        from: 0,
        limit: PAGE_RECORDS,
    });
    let Mail::Read {
        from: 0,
        limit: PAGE_RECORDS,
        mut reply,
    } = stage.registry.host().mail[&session].try_recv().unwrap()
    else {
        panic!("read")
    };
    assert!(
        stage.down.try_recv().is_err(),
        "take did not wait for a reply"
    );
    assert!(reply.send(Ok(opening())));
    assert!(
        matches!(stage.down.try_recv().unwrap(), Down::Page { tag: 2, records, .. } if records.len() == 2)
    );
    stage.take(Up::Read {
        tag: 3,
        session: "missing".into(),
        from: 0,
        limit: 1,
    });
    assert!(matches!(
        stage.down.try_recv().unwrap(),
        Down::Failed { tag: 3, .. }
    ));
    stage.take(Up::Read {
        tag: 4,
        session,
        from: 0,
        limit: PAGE_RECORDS + 1,
    });
    assert!(
        matches!(stage.down.try_recv().unwrap(), Down::Failed { tag: 4, error } if error == "PageLimit")
    );

    let (registry, posts) = channel();
    let (send, down) = channel();
    let mut connection = Connection::new(registry, send.into());
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
    });
    down.try_recv().unwrap();
    connection.take(Up::Create {
        auto: false,
        tag: 9,
        profile: "no".into(),
        directory: String::new(),
    });
    let Post::Create {
        id: None,
        mut reply,
        ..
    } = posts.try_recv().unwrap()
    else {
        panic!("create")
    };
    assert!(reply.send(Err(lh_core::error::Error::new("NoProfile"))));
    assert!(matches!(
        down.try_recv().unwrap(),
        Down::Failed { tag: 9, .. }
    ));
}

#[test]
fn watch_replaces_its_sink_and_subscription_capacity_is_bounded() {
    let (registry, posts) = channel();
    let (send, down) = channel();
    let mut connection = Connection::new(registry, send.into());
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
    });
    down.try_recv().unwrap();
    connection.take(Up::Watch);
    let Post::Watch(mut first) = posts.try_recv().unwrap() else {
        panic!("watch")
    };
    connection.take(Up::Watch);
    let Post::Watch(mut second) = posts.try_recv().unwrap() else {
        panic!("watch")
    };
    assert!(!first.send(vec![]));
    assert!(second.send(vec![]));
    assert!(matches!(down.try_recv().unwrap(), Down::Briefs { briefs } if briefs.is_empty()));
    for index in 0..SUBSCRIPTIONS {
        connection.take(Up::Subscribe {
            session: index.to_string(),
        });
        posts.try_recv().unwrap();
        assert!(!connection.is_closed());
    }
    connection.take(Up::Subscribe {
        session: "0".into(),
    });
    posts.try_recv().unwrap();
    assert!(!connection.is_closed(), "replacement needs no extra slot");
    connection.take(Up::Subscribe {
        session: "overflow".into(),
    });
    assert!(connection.is_closed());
    assert!(!second.send(vec![]));
}

#[test]
fn a_connection_mirrors_a_turn_from_real_actors() {
    let dir = Dir::new();
    let registry = daemon(&dir, 8);
    let (send, down) = channel();
    let mut connection = Connection::new(registry.clone(), send.into());
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
    });
    assert!(matches!(heard(&down), Down::Hello { .. }));
    connection.take(Up::Create {
        auto: false,
        tag: 1,
        profile: "default".into(),
        directory: String::new(),
    });
    let Down::Created { session, .. } = heard(&down) else {
        panic!("created")
    };
    connection.take(Up::Subscribe {
        session: session.clone(),
    });
    connection.take(Up::Prompt {
        session: session.clone(),
        key: 1,
        text: "hello".into(),
    });
    let mut mirror = Mirror::new(PAGE_RECORDS);
    loop {
        let Down::Event { event, .. } = heard(&down) else {
            panic!("event")
        };
        let done = matches!(&event, Event::Record { record, .. } if matches!(record.as_ref(), Record::Done(_)));
        mirror.apply(event);
        if done {
            break;
        }
    }
    assert_eq!(mirror.glance.turns, 1);
    assert!(mirror.history().next() > 2);
    while let Some(Want::Read { from, limit }) = mirror.want(true) {
        connection.take(Up::Read {
            tag: 2,
            session: session.clone(),
            from,
            limit,
        });
        loop {
            if let Down::Page { from, records, .. } = heard(&down) {
                mirror.page(from, records);
                break;
            }
        }
    }
    assert_eq!(mirror.history().first(), 0);
    registry.send(Post::Close).ok().unwrap();
}

#[test]
fn unopened_prompt_is_refused_directly_without_a_subscription() {
    let mut stage = Stage::new();
    stage.hello();
    stage.take(Up::Prompt {
        session: "missing".into(),
        key: 9,
        text: "keep me".into(),
    });
    assert!(matches!(stage.down.try_recv().unwrap(), Down::Event {
        session, event: Event::Refused { client, key: 9, .. }
    } if session == "missing" && client == CLIENT));
}

#[test]
fn hello_attendance_creates_and_promotes_roots() {
    attendance(false);
    attendance(true);
}

fn attendance(attended: bool) {
    let (registry, posts) = channel();
    let (send, down) = channel();
    let mut connection = Connection::new(registry, send.into());
    connection.take(Up::Hello {
        version: VERSION,
        client: CLIENT.into(),
        attended,
    });
    down.try_recv().unwrap();
    connection.take(Up::Create {
        tag: 2,
        profile: "p".into(),
        directory: String::new(),
        auto: false,
    });
    assert!(matches!(
        posts.try_recv().unwrap(),
        Post::Create {
            tree: Some((false, human)),
            ..
        } if human == attended
    ));
    let mut config = config();
    config.grant.tree.attended = false;
    let state = lh_session::fold::State::replay(&opening()).unwrap();
    let (mut machine, _) = lh_session::machine::Machine::new(config, state).unwrap();
    connection.take(Up::Prompt {
        session: "root".into(),
        key: 1,
        text: "work".into(),
    });
    let Post::Mail {
        mail: Mail::Submit { input, .. },
        ..
    } = posts.try_recv().unwrap()
    else {
        panic!("prompt")
    };
    machine.handle(input, now(1));
    assert_eq!(machine.state().grant().unwrap().tree.attended, attended);
}
