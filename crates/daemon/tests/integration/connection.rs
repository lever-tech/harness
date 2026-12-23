use lh_client::{
    mirror::{Mirror, WantStep},
    protocol::{Down, Event, Launch, PARENT_CLIENT, Up, VERSION},
    record::Record,
};
use lh_core::{model::Effort, policy::Approval, record::InputOrigin, time::Moment};
use lh_daemon::{
    actor::{Mail, Sink},
    connection::{Connection, House, PAGE_RECORDS, SUBSCRIPTIONS},
    journal::Journal,
    registry::{Post, Registry},
};
use lh_session::machine::Input;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel},
    },
};

use super::common::*;

struct Stage {
    _dir: Dir,
    registry: Registry<Played>,
    posts: Receiver<Post>,
    house: Arc<House>,
    connection: Connection,
    down: Receiver<Down>,
}

/// Which lh the owner on a stage is.
const BUILD: &str = "this";

/// The most messages a helper reads before it fails, so no wait is unbounded.
const MESSAGES: usize = 64;

fn hello(build: &str) -> Up {
    Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
        build: build.into(),
    }
}

impl Stage {
    fn new() -> Self {
        let dir = Dir::new();
        let (registry, posts) = Registry::new(dir.0.path().to_owned(), Played::default(), 128);
        let house = House::new(BUILD.into(), Journal::default());
        let (send, down) = channel();
        let connection = Connection::new(registry.inbox(), house.clone(), send.into());
        Self {
            _dir: dir,
            registry,
            posts,
            house,
            connection,
            down,
        }
    }

    /// One more connection to the same owner.
    fn another(&self) -> (Connection, Receiver<Down>) {
        let (send, down) = channel();
        let connection = Connection::new(self.registry.inbox(), self.house.clone(), send.into());

        (connection, down)
    }

    /// Hands the registry what the connections posted. False once it is done.
    fn deliver(&mut self) -> bool {
        let mut goes_on = true;

        while let Ok(post) = self.posts.try_recv() {
            goes_on &= self.registry.deliver(post, Moment::from_millis(0));
        }
        goes_on
    }

    fn take(&mut self, up: Up) {
        self.connection.take(up);
        assert!(self.deliver());
    }

    fn hello(&mut self) {
        self.take(Up::Hello {
            attended: false,
            version: VERSION,
            client: CLIENT.into(),
            build: String::new(),
        });
        assert!(matches!(
            self.down.try_recv().unwrap(),
            Down::Hello {
                version: VERSION,
                ..
            }
        ));
    }

    fn create(&mut self) -> String {
        self.take(Up::Create {
            auto: false,
            tag: 1,
            profile: "test".into(),
            directory: String::new(),
            shells: Vec::new(),
            model: None,
            effort: None,
            archived: false,
        });
        let Down::Created { tag: 1, session } = self.down.try_recv().unwrap() else {
            panic!("created")
        };
        session
    }

    fn subscriber(&mut self, session: &str) -> Sink<Event> {
        self.take(Up::Subscribe {
            session: session.into(),
            after: None,
        });
        let Mail::Subscribe { view: sink, .. } =
            self.registry.host().mail[session].try_recv().unwrap()
        else {
            panic!("subscription")
        };
        sink
    }
}

#[test]
fn hello_is_first_and_agrees_on_version_and_client_identity() {
    for client in [
        PARENT_CLIENT,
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
            build: String::new(),
        });
        assert!(matches!(
            stage.down.try_recv().unwrap(),
            Down::Hello {
                version: VERSION,
                ..
            }
        ));
        assert!(stage.connection.is_closed());
        stage.take(Up::Create {
            auto: false,
            tag: 1,
            profile: "ignored".into(),
            directory: String::new(),
            shells: Vec::new(),
            model: None,
            effort: None,
            archived: false,
        });
        assert!(stage.registry.host().started.is_empty());
    }
    let mut stage = Stage::new();
    stage.take(Up::Hello {
        attended: false,
        version: VERSION + 1,
        client: CLIENT.into(),
        build: String::new(),
    });
    assert!(matches!(
        stage.down.try_recv().unwrap(),
        Down::Hello {
            version: VERSION,
            ..
        }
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
        build: String::new(),
    });
    assert!(stage.connection.is_closed());
}

#[test]
fn an_owner_nobody_uses_leaves_for_a_client_that_starts_another_lh() {
    let greeted = |down: &Receiver<Down>| {
        matches!(
            down.try_recv(),
            Ok(Down::Hello {
                version: VERSION,
                ..
            })
        )
    };

    // Nobody else is here and no turn runs: it leaves, and answers nothing.
    let mut stage = Stage::new();
    stage.connection.take(hello("another"));
    assert!(!stage.deliver());
    assert!(stage.down.try_recv().is_err());
    assert!(stage.connection.is_closed());

    // The lh it is, and a client that starts none, are answered unasked.
    for build in [BUILD, ""] {
        let mut stage = Stage::new();
        stage.connection.take(hello(build));
        assert!(stage.posts.try_recv().is_err());
        assert!(greeted(&stage.down));
        assert!(!stage.connection.is_closed());
    }

    // Somebody else is here: it stays, until they have gone.
    let mut stage = Stage::new();
    stage.hello();
    let (mut second, down) = stage.another();
    second.take(hello("another"));
    assert!(stage.posts.try_recv().is_err());
    assert!(greeted(&down));
    assert!(!second.is_closed());

    let (third, down) = stage.another();
    drop(std::mem::replace(&mut stage.connection, third));
    drop(second);
    stage.connection.take(hello("another"));
    assert!(!stage.deliver());
    assert!(down.try_recv().is_err());

    // A turn may run: it stays, and serves the client.
    let mut stage = Stage::new();
    stage.hello();
    stage.create();
    let (next, down) = stage.another();
    drop(std::mem::replace(&mut stage.connection, next));
    stage.take(hello("another"));
    assert!(greeted(&down));
    assert!(!stage.connection.is_closed());
}

#[test]
fn a_hello_of_another_version_is_read_for_what_every_version_says() {
    let other = |build: &str| {
        let version = VERSION + 1;
        format!(r#"{{"type":"hello","version":{version},"novel":[1],"build":"{build}"}}"#)
    };

    // It is told this version, and is not served.
    let mut stage = Stage::new();
    stage.connection.read(other("").as_bytes());
    assert!(stage.deliver());
    assert!(matches!(
        stage.down.try_recv().unwrap(),
        Down::Hello {
            version: VERSION,
            ..
        }
    ));
    assert!(stage.connection.is_closed());

    // It too is made way for by an owner nobody uses.
    let mut stage = Stage::new();
    stage.connection.read(other("another").as_bytes());
    assert!(!stage.deliver());
    assert!(stage.down.try_recv().is_err());

    // One that is used answers, so the client can say why it cannot go on.
    let mut stage = Stage::new();
    stage.hello();
    let (mut second, down) = stage.another();
    second.read(other("another").as_bytes());
    assert!(matches!(
        down.try_recv().unwrap(),
        Down::Hello {
            version: VERSION,
            ..
        }
    ));
    assert!(second.is_closed());

    // Only a first message is read so, and only a hello.
    stage.connection.read(other("").as_bytes());
    assert!(stage.connection.is_closed());
    assert!(stage.down.try_recv().is_err());

    let mut stage = Stage::new();
    stage.connection.read(br#"{"type":"watch","version":9}"#);
    assert!(stage.connection.is_closed());
    assert!(stage.down.try_recv().is_err());
}

#[test]
fn concurrent_arrivals_during_yield_follow_its_decision() {
    let greeted = |down: &Receiver<Down>| {
        matches!(
            down.try_recv(),
            Ok(Down::Hello {
                version: VERSION,
                ..
            })
        )
    };

    // A same-build client arriving while an upgrade Yield is in flight is not
    // greeted on a dying daemon, and neither is one arriving after it left.
    let mut stage = Stage::new();
    stage.connection.take(hello("another"));
    let (mut second, second_down) = stage.another();
    second.take(hello(BUILD));
    assert!(second_down.try_recv().is_err());

    assert!(!stage.deliver());
    assert!(stage.down.try_recv().is_err());
    assert!(stage.connection.is_closed());
    assert!(second_down.try_recv().is_err());
    assert!(second.is_closed());

    let (mut third, third_down) = stage.another();
    third.take(hello(BUILD));
    assert!(third_down.try_recv().is_err());
    assert!(third.is_closed());

    // When a turn is running, the daemon stays and greets both the yielding
    // client and any concurrent arrival.
    let mut stage = Stage::new();
    stage.hello();
    stage.create();
    let (next, down) = stage.another();
    drop(std::mem::replace(&mut stage.connection, next));
    stage.connection.take(hello("another"));

    let (mut concurrent, concurrent_down) = stage.another();
    concurrent.take(hello(BUILD));
    assert!(concurrent_down.try_recv().is_err());

    assert!(stage.deliver());
    assert!(greeted(&down));
    assert!(!stage.connection.is_closed());
    assert!(greeted(&concurrent_down));
    assert!(!concurrent.is_closed());

    // An unserved other-version hello never inflates the client count.
    let other = format!(
        r#"{{"type":"hello","version":{},"novel":[1],"build":"{BUILD}"}}"#,
        VERSION + 1
    );
    let mut stage = Stage::new();
    stage.connection.read(other.as_bytes());
    assert!(greeted(&stage.down));
    assert!(stage.connection.is_closed());

    let (mut next, next_down) = stage.another();
    next.take(hello("another"));
    assert!(!stage.deliver());
    assert!(next_down.try_recv().is_err());
    assert!(next.is_closed());

    // An unserved hello awaiting Yield faults on any second hello instead of
    // re-entering greet or inflating the client count.
    let other_new = format!(
        r#"{{"type":"hello","version":{},"novel":[1],"build":"another"}}"#,
        VERSION + 1
    );
    let mut stage = Stage::new();
    stage.connection.read(other_new.as_bytes());
    assert!(!stage.connection.is_closed());
    stage.connection.read(other_new.as_bytes());
    assert!(stage.connection.is_closed());

    let mut stage = Stage::new();
    stage.connection.read(other_new.as_bytes());
    stage.connection.take(hello(BUILD));
    assert!(stage.connection.is_closed());
    assert!(!stage.deliver());
}

#[test]
fn subscriptions_are_tagged_replaced_and_left() {
    let mut stage = Stage::new();
    stage.hello();
    let session = stage.create();
    let mut first = stage.subscriber(&session);
    let mut second = stage.subscriber(&session);
    assert!(!first.send(Event::Status {
        status: None,
        runtime: Default::default()
    }));
    assert!(second.send(Event::Status {
        status: None,
        runtime: Default::default()
    }));
    assert!(
        matches!(stage.down.try_recv().unwrap(), Down::Event { session: id, event: Event::Status { status: None, .. } } if id == session)
    );
    stage.take(Up::Leave {
        session: session.clone(),
    });
    assert!(matches!(
        stage.registry.host().mail[&session].try_recv(),
        Ok(Mail::Leave)
    ));
    assert!(!second.send(Event::Status {
        status: None,
        runtime: Default::default()
    }));
    let mut third = stage.subscriber(&session);
    assert!(third.send(Event::Status {
        status: None,
        runtime: Default::default()
    }));
    drop(stage.connection);
    assert!(!third.send(Event::Status {
        status: None,
        runtime: Default::default()
    }));
}

#[test]
fn one_down_refusal_closes_every_subscription_and_future_action() {
    let (registry, posts) = channel();
    let available = Arc::new(AtomicBool::new(true));
    let flag = available.clone();
    let mut connection = Connection::new(
        registry,
        House::new(String::new(), Journal::default()),
        Sink::new(move |_| flag.load(Ordering::Acquire)),
    );
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
        build: String::new(),
    });
    let mut sinks = Vec::new();
    for session in ["first", "second"] {
        connection.take(Up::Subscribe {
            session: session.into(),
            after: None,
        });
        let Post::Mail {
            mail: Mail::Subscribe { view: sink, .. },
            ..
        } = posts.try_recv().unwrap()
        else {
            panic!("subscription")
        };
        sinks.push(sink);
    }
    available.store(false, Ordering::Release);
    assert!(!sinks[0].send(Event::Status {
        status: None,
        runtime: Default::default()
    }));
    available.store(true, Ordering::Release);
    assert!(!sinks[1].send(Event::Status {
        status: None,
        runtime: Default::default()
    }));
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
        tag: 7,
        session: session.clone(),
        key: 7,
        text: "hello".into(),
        load: Vec::new(),
        files: Vec::new(),
    });
    stage.take(Up::Compact {
        tag: 8,
        session: session.clone(),
    });
    stage.take(Up::Withdraw {
        session: session.clone(),
        inputs: vec![7],
    });
    stage.take(Up::Stop {
        session: session.clone(),
        children: false,
    });
    stage.take(Up::Answer {
        session: session.clone(),
        call: "call".into(),
        approval: Approval::Deny,
        note: Some("not this".into()),
    });
    stage.take(Up::Rewind {
        tag: 9,
        session: session.clone(),
        to: 4,
    });
    stage.take(Up::Set {
        tag: 10,
        session: session.clone(),
        name: Some(String::new()),
        effort: Some(Effort::High),
        profile: None,
        shell: None,
        switch: None,
        model: None,
        agent_model: None,
        agent_effort: None,
        agent_max: None,
    });
    stage.take(Up::Set {
        tag: 11,
        session: session.clone(),
        name: Some("review".into()),
        effort: None,
        profile: None,
        shell: None,
        switch: None,
        model: None,
        agent_model: None,
        agent_effort: None,
        agent_max: None,
    });
    let inputs: Vec<_> = stage.registry.host().mail[&session]
        .try_iter()
        .filter_map(|mail| match mail {
            Mail::Input(input) | Mail::Submit { input, .. } => Some(input),
            _ => None,
        })
        .collect();
    assert!(matches!(&inputs[0], Input::Prompt { own: None,
        attended: false, client, key: 7, text, origin: InputOrigin::View, grant: None, files: _ } if client == CLIENT && text == "hello"));
    assert!(matches!(&inputs[1], Input::Compact));
    assert!(matches!(&inputs[2], Input::Withdraw { inputs } if inputs == &[7]));
    assert!(matches!(&inputs[3], Input::Stop));
    assert!(matches!(
        &inputs[4],
        Input::Answer { call, approval: Approval::Deny, note: Some(note) }
            if call == "call" && note == "not this"
    ));
    assert!(matches!(&inputs[5], Input::Rewind { to: 4 }));

    // An empty name clears it; what is absent stays.
    let changes = [
        (10, Some(None), Some(Some(Effort::High))),
        (11, Some(Some("review")), None),
    ];
    for (input, (_wanted, name, effort)) in inputs[6..].iter().zip(changes) {
        let Input::Settings { change } = input else {
            panic!("a change of settings");
        };
        assert_eq!(change.name.as_ref().map(Option::as_deref), name);
        assert_eq!(change.effort, effort);
    }
    assert_eq!(inputs.len(), 8);

    // A profile, a shell and a switch go as they are named. Words no line
    // could be run with are refused here, and no session hears of them.
    let off = lh_core::record::Switch {
        tool: lh_core::tool::Builtin::Mcp,
        name: "jira".into(),
        on: false,
    };
    let moved = |key, words: &[&str]| Up::Set {
        tag: key,
        session: session.clone(),
        name: None,
        effort: None,
        profile: Some("other".into()),
        shell: Some(Launch {
            name: "shell".into(),
            words: words.iter().map(|word| (*word).to_owned()).collect(),
        }),
        switch: Some(Box::new(off.clone())),
        model: None,
        agent_model: None,
        agent_effort: None,
        agent_max: None,
    };
    stage.take(moved(12, &["/srv"]));
    stage.take(moved(13, &["a\0b"]));

    let mail = stage.registry.host().mail[&session].try_iter();
    let changes: Vec<_> = mail
        .filter_map(|mail| match mail {
            Mail::Submit {
                input: Input::Settings { change },
                ..
            } => Some(change),
            _ => None,
        })
        .collect();
    let [change] = &changes[..] else {
        panic!("one change of settings");
    };
    assert_eq!(change.profile.as_deref(), Some("other"));
    assert_eq!(
        change.shell,
        Some(("shell".to_owned(), vec!["/srv".to_owned()]))
    );
    assert_eq!(change.switch.as_ref(), Some(&off));
    assert!(matches!(
        stage.down.try_recv().unwrap(),
        Down::Failed { tag: 13, error }
            if error.code == "InvalidArgv"
    ));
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
        before: 2,
        limit: PAGE_RECORDS,
    });
    let Mail::Read {
        before: 2,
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
    assert!(reply.send(Ok((0, opening()))));
    assert!(
        matches!(stage.down.try_recv().unwrap(), Down::Page { tag: 2, records, .. } if records.len() == 2)
    );
    stage.take(Up::Read {
        tag: 3,
        session: "missing".into(),
        before: 1,
        limit: 1,
    });
    assert!(matches!(
        stage.down.try_recv().unwrap(),
        Down::Failed { tag: 3, .. }
    ));
    stage.take(Up::Read {
        tag: 4,
        session,
        before: 1,
        limit: PAGE_RECORDS + 1,
    });
    assert!(
        matches!(stage.down.try_recv().unwrap(), Down::Failed { tag: 4, error } if error.code == "PageLimit")
    );

    let (registry, posts) = channel();
    let (send, down) = channel();
    let mut connection = Connection::new(
        registry,
        House::new(String::new(), Journal::default()),
        send.into(),
    );
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
        build: String::new(),
    });
    down.try_recv().unwrap();
    connection.take(Up::Create {
        auto: false,
        tag: 9,
        profile: "no".into(),
        directory: String::new(),
        shells: Vec::new(),
        model: None,
        effort: None,
        archived: false,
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
    let mut connection = Connection::new(
        registry,
        House::new(String::new(), Journal::default()),
        send.into(),
    );
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
        build: String::new(),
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
    assert!(!first.send(Down::Briefs { briefs: vec![] }));
    assert!(second.send(Down::Briefs { briefs: vec![] }));
    assert!(matches!(down.try_recv().unwrap(), Down::Briefs { briefs } if briefs.is_empty()));
    let mut held = Vec::new();
    for index in 0..SUBSCRIPTIONS {
        connection.take(Up::Subscribe {
            session: index.to_string(),
            after: None,
        });
        held.push(posts.try_recv().unwrap());
        assert!(!connection.is_closed());
    }
    connection.take(Up::Subscribe {
        session: "0".into(),
        after: None,
    });
    held[0] = posts.try_recv().unwrap();
    assert!(!connection.is_closed(), "replacement needs no extra slot");
    connection.take(Up::Subscribe {
        session: "overflow".into(),
        after: None,
    });
    assert!(connection.is_closed());
    assert!(!second.send(Down::Briefs { briefs: vec![] }));
}

#[test]
fn a_connection_mirrors_a_turn_from_real_actors() {
    let dir = Dir::new();
    let registry = daemon(&dir, 8);
    let (send, down) = channel();
    let mut connection = Connection::new(
        registry.clone(),
        House::new(String::new(), Journal::default()),
        send.into(),
    );
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
        build: String::new(),
    });
    assert!(matches!(heard(&down), Down::Hello { .. }));
    connection.take(Up::Create {
        auto: false,
        tag: 1,
        profile: "default".into(),
        directory: String::new(),
        shells: Vec::new(),
        model: None,
        effort: None,
        archived: false,
    });
    let Down::Created { session, .. } = heard(&down) else {
        panic!("created")
    };
    connection.take(Up::Subscribe {
        session: session.clone(),
        after: None,
    });
    connection.take(Up::Prompt {
        tag: 1,
        session: session.clone(),
        key: 1,
        text: "hello".into(),
        load: Vec::new(),
        files: Vec::new(),
    });
    let mut mirror = Mirror::new("s");
    loop {
        let event = match heard(&down) {
            Down::Event { event, .. } => event,
            Down::Done { .. } => continue,
            other => panic!("event, got {other:?}"),
        };
        let done = matches!(&event, Event::Record { record, .. } if matches!(record.as_ref(), Record::Done(_)));
        mirror.apply(event, None, 0, 0);
        if done {
            break;
        }
    }
    assert_eq!(mirror.glance.turns, 1);
    assert!(mirror.history().next() > 2);
    let mut tag = 0;
    while let WantStep::Send(Up::Read { before, limit, .. }) = mirror.want(&mut tag, true) {
        connection.take(Up::Read {
            tag: 2,
            session: session.clone(),
            before,
            limit,
        });
        loop {
            if let Down::Page { from, records, .. } = heard(&down) {
                mirror.page(tag, from, records, None, 0);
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
        tag: 9,
        session: "missing".into(),
        key: 9,
        text: "keep me".into(),
        load: Vec::new(),
        files: Vec::new(),
    });
    assert!(matches!(
        stage.down.try_recv().unwrap(),
        Down::Failed { tag: 9, .. }
    ));
}

/// Where a session begins, and where each of its shells runs, are the
/// registry's to resolve: the connection only carries them there.
#[test]
fn a_new_session_carries_its_directory_and_where_each_shell_runs() {
    let (registry, posts) = channel();
    let (send, down) = channel();
    let mut connection = Connection::new(
        registry,
        House::new(String::new(), Journal::default()),
        send.into(),
    );
    connection.take(hello(""));
    down.try_recv().unwrap();
    connection.take(Up::Create {
        tag: 3,
        profile: "p".into(),
        directory: "/srv".into(),
        shells: vec![
            (None, "work".into()),
            (Some("box".to_owned()), "/tmp".into()),
        ],
        auto: false,
        model: None,
        effort: None,
        archived: false,
    });

    let Post::Create {
        directory, shells, ..
    } = posts.try_recv().unwrap()
    else {
        panic!("create")
    };
    assert_eq!(directory.as_deref(), Some(Path::new("/srv")));
    assert_eq!(
        shells,
        [
            (None, "work".to_owned()),
            (Some("box".to_owned()), "/tmp".to_owned()),
        ]
    );
}

#[test]
fn hello_attendance_creates_and_promotes_roots() {
    attendance(false);
    attendance(true);
}

fn attendance(attended: bool) {
    let (registry, posts) = channel();
    let (send, down) = channel();
    let mut connection = Connection::new(
        registry,
        House::new(String::new(), Journal::default()),
        send.into(),
    );
    connection.take(Up::Hello {
        version: VERSION,
        client: CLIENT.into(),
        attended,
        build: String::new(),
    });
    down.try_recv().unwrap();
    connection.take(Up::Create {
        tag: 2,
        profile: "p".into(),
        directory: String::new(),
        shells: Vec::new(),
        auto: false,
        model: None,
        effort: None,
        archived: false,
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
        tag: 1,
        session: "root".into(),
        key: 1,
        text: "work".into(),
        load: Vec::new(),
        files: Vec::new(),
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

#[test]
fn a_prompt_goes_with_its_files_and_the_files_of_a_profile_are_listed() {
    let mut stage = Stage::new();
    stage.hello();
    let session = stage.create();

    stage.take(Up::Prompt {
        tag: 7,
        session: session.clone(),
        key: 7,
        text: "see @docs/notes".into(),
        load: vec!["docs/notes".into()],
        files: Vec::new(),
    });
    let sent: Vec<_> = stage.registry.host().mail[&session]
        .try_iter()
        .filter_map(|mail| match mail {
            Mail::Submit { input, load, .. } => Some((input, load)),
            _ => None,
        })
        .collect();
    let [(Input::Prompt { text, .. }, load)] = &sent[..] else {
        panic!("one prompt");
    };
    assert_eq!(
        (text.as_str(), &load[..]),
        ("see @docs/notes", ["docs/notes".to_owned()].as_slice())
    );

    stage.take(Up::Loadable {
        tag: 5,
        profile: "review".into(),
    });
    let Down::Loadable { tag: 5, files } = stage.down.try_recv().unwrap() else {
        panic!("the files")
    };
    let names: Vec<_> = files.iter().map(|file| file.name.as_str()).collect();
    assert_eq!(names, ["review/notes"]);
    assert_eq!(files[0].about, "What review reads.");
}

#[test]
fn an_upload_goes_to_its_session_whole_and_comes_back_as_the_file_it_became() {
    use lh_client::protocol::{Uploaded, UploadedKind};

    let mut stage = Stage::new();
    stage.hello();
    let session = stage.create();
    let png = lh_testkit::png();

    stage.take(Up::Upload {
        tag: 7,
        session: session.clone(),
        name: "shot.png".into(),
        data: lh_core::base64::standard(&png),
    });
    let Mail::Upload {
        name,
        bytes,
        mut reply,
    } = stage.registry.host().mail[&session].try_recv().unwrap()
    else {
        panic!("an upload")
    };
    assert_eq!(
        (name.as_str(), bytes.as_slice()),
        ("shot.png", png.as_slice())
    );

    // What the session stored comes back by the digest a prompt names it by.
    let file = Uploaded {
        id: "a".repeat(64),
        name: "shot.png".into(),
        kind: UploadedKind::Media,
        bytes: png.len(),
    };
    assert!(reply.send(Ok(file.clone())));
    let Down::Uploaded {
        tag: 7,
        session: heard,
        file: came,
    } = stage.down.try_recv().unwrap()
    else {
        panic!("the file")
    };
    assert_eq!((heard.as_str(), came), (session.as_str(), file));
}

#[test]
fn an_upload_that_is_no_file_or_no_base64_is_refused_before_any_session_hears_of_it() {
    use lh_client::protocol::UPLOAD_LIMIT;

    let mut stage = Stage::new();
    stage.hello();
    let session = stage.create();

    let refused = |stage: &mut Stage, name: &str, data: String| {
        stage.take(Up::Upload {
            tag: 8,
            session: session.clone(),
            name: name.into(),
            data,
        });
        let Down::Failed { tag, error } = stage.down.try_recv().unwrap() else {
            panic!("refused")
        };
        assert_eq!(tag, 8);
        assert_eq!(error.code, "InvalidUpload");
        assert!(stage.registry.host().mail[&session].try_recv().is_err());
        error.display_detail().to_owned()
    };

    assert!(refused(&mut stage, "a/b.png", "AAAA".into()).contains("is not a file name"));
    assert!(refused(&mut stage, "shot.png", "not base64!".into()).contains("is not base64"));
    // The most an upload may carry, and the base64 that fits it.
    // (UPLOAD_LIMIT + 1) = 8_388_609 is divisible by 3, and base64("aaa") == "YWFh".
    let over = "YWFh".repeat((UPLOAD_LIMIT + 1) / 3);
    assert!(refused(&mut stage, "huge.txt", over).contains("is over 8 MiB"));
}

#[test]
fn a_prompt_naming_more_files_than_can_be_attached_is_refused_whole() {
    use lh_core::media::FILES_LIMIT;

    let mut stage = Stage::new();
    stage.hello();
    let session = stage.create();
    let file = lh_client::protocol::Attached {
        id: "a".repeat(64),
        name: "shot.png".into(),
    };

    stage.take(Up::Prompt {
        tag: 9,
        session: session.clone(),
        key: 9,
        text: "see".into(),
        load: Vec::new(),
        files: vec![file; FILES_LIMIT + 1],
    });
    let Down::Failed { tag, error } = stage.down.try_recv().unwrap() else {
        panic!("refused")
    };
    assert_eq!((tag, error.code.as_str()), (9, "InvalidPrompt"));
    assert!(stage.registry.host().mail[&session].try_recv().is_err());
}

#[test]
fn prompt_refusal_is_delivered_via_down_failed_with_structured_wire_error() {
    let mut stage = Stage::new();
    stage.hello();
    let session = stage.create();

    stage.take(Up::Prompt {
        tag: 42,
        session: session.clone(),
        key: 99,
        text: "bad prompt".into(),
        load: Vec::new(),
        files: Vec::new(),
    });
    let Mail::Submit { mut taken, .. } = stage.registry.host().mail[&session].try_recv().unwrap()
    else {
        panic!("submit")
    };
    let error = lh_client::protocol::WireError::from(
        &lh_core::Error::new("InvalidPrompt")
            .with(lh_core::error::Fact::Told("empty or too large".into())),
    );
    assert!(taken.send(Err(error)));

    let Down::Failed { tag, error } = stage.down.try_recv().unwrap() else {
        panic!("expected Down::Failed")
    };
    assert_eq!(tag, 42);
    assert_eq!(error.code, "InvalidPrompt");
    assert!(!error.summary.contains('\n'));
    assert!(
        error.summary.contains("InvalidPrompt") || error.summary.contains("empty or too large")
    );
}

#[test]
fn hello_advertises_configured_path_when_known() {
    let (registry, _posts) = channel();
    let (send, down) = channel();
    let house = House::with_config(
        String::new(),
        Some("/etc/lh/custom.yaml".into()),
        Journal::default(),
    );
    let mut connection = Connection::new(registry, house, send.into());
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
        build: String::new(),
    });
    assert!(matches!(
        down.try_recv().unwrap(),
        Down::Hello {
            version: VERSION,
            config: Some(config),
        } if config == "/etc/lh/custom.yaml"
    ));
}

#[test]
fn dropped_subscriptions_are_pruned_before_enforcing_subscription_limit() {
    let (registry, posts) = channel();
    let (send, _down) = channel();
    let mut connection = Connection::new(
        registry,
        House::new(String::new(), Journal::default()),
        send.into(),
    );
    connection.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
        build: String::new(),
    });

    // Subscribe to more than SUBSCRIPTIONS sessions whose actors drop the view
    // sink (e.g. unknown, retired, or deleted sessions). Dead entries must be
    // pruned rather than accumulating and closing the connection.
    for index in 0..(SUBSCRIPTIONS + 16) {
        connection.take(Up::Subscribe {
            session: format!("dead-{index}"),
            after: None,
        });
        drop(posts.try_recv().unwrap());
        assert!(!connection.is_closed(), "closed at dead-{index}");
    }

    // Holding SUBSCRIPTIONS live sinks still enforces the bound.
    let mut live = Vec::new();
    for index in 0..SUBSCRIPTIONS {
        connection.take(Up::Subscribe {
            session: format!("live-{index}"),
            after: None,
        });
        live.push(posts.try_recv().unwrap());
        assert!(!connection.is_closed());
    }
    connection.take(Up::Subscribe {
        session: "one-too-many".into(),
        after: None,
    });
    assert!(connection.is_closed());
}

#[test]
fn leave_prunes_actor_view_promptly_without_spurious_events_to_other_clients() {
    use lh_daemon::actor::{Actor, Report};
    use lh_host::file::Directory;
    use std::sync::mpsc::sync_channel;

    let dir = Dir::new();
    let (reports_tx, reports_rx) = channel::<Report>();
    let (mut actor, mailbox) = Actor::create(
        &Directory::open(dir.0.path()).unwrap(),
        &opening(),
        config(),
        Echo,
        now(0),
    )
    .unwrap();
    actor.watch(
        Box::new(move |report| {
            let _ = reports_tx.send(report);
        }),
        now(0),
    );
    assert_eq!(reports_rx.try_recv().unwrap().views, 0);

    let (registry_tx, registry_rx) = channel();
    let house = House::new(String::new(), Journal::default());
    let (down1_tx, down1_rx) = sync_channel(16);
    let (down2_tx, down2_rx) = sync_channel(16);
    let mut c1 = Connection::new(registry_tx.clone(), house.clone(), down1_tx.into());
    let mut c2 = Connection::new(registry_tx, house, down2_tx.into());

    for (conn, rx) in [(&mut c1, &down1_rx), (&mut c2, &down2_rx)] {
        conn.take(Up::Hello {
            attended: false,
            version: VERSION,
            client: CLIENT.into(),
            build: String::new(),
        });
        assert!(matches!(rx.try_recv().unwrap(), Down::Hello { .. }));
        conn.take(Up::Subscribe {
            session: "s".into(),
            after: None,
        });
        let Post::Mail { mail, .. } = registry_rx.try_recv().unwrap() else {
            panic!("expected Mail::Subscribe");
        };
        assert!(actor.deliver(mail, now(1)));
        assert!(matches!(
            rx.try_recv().unwrap(),
            Down::Event {
                event: Event::Head { .. },
                ..
            }
        ));
    }
    assert_eq!(reports_rx.try_recv().unwrap().views, 1);
    assert_eq!(reports_rx.try_recv().unwrap().views, 2);

    // Client 1 leaves: Report.views drops to 1 immediately and Client 2 gets no spurious event.
    c1.take(Up::Leave {
        session: "s".into(),
    });
    let Post::Mail { mail, .. } = registry_rx.try_recv().unwrap() else {
        panic!("expected Mail::Leave");
    };
    assert!(actor.deliver(mail, now(2)));
    assert_eq!(reports_rx.try_recv().unwrap().views, 1);
    assert!(down2_rx.try_recv().is_err());

    // Client 2 drops without sending Up::Leave: Drop sends Mail::Leave and views drops to 0.
    drop(c2);
    let Post::Mail { mail, .. } = registry_rx.try_recv().unwrap() else {
        panic!("expected Mail::Leave on drop");
    };
    assert!(actor.deliver(mail, now(3)));
    assert_eq!(reports_rx.try_recv().unwrap().views, 0);
    drop(mailbox);
}

#[test]
fn fork_and_restore_deliver_briefs_strictly_before_reply() {
    let dir = Dir::new();
    let sessions = dir.0.path().join("sessions");
    lh_host::file::create_dir(&sessions).unwrap();

    let (registry, posts) = Registry::new(sessions, Threads, 8);
    let inbox = registry.inbox();
    let thread = std::thread::spawn(move || registry.run(posts, || Moment::from_millis(0)));

    let house = House::new(String::new(), Journal::default());
    let (send, down) = channel();
    let mut conn = Connection::new(inbox.clone(), house, send.into());
    conn.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
        build: String::new(),
    });
    assert!(matches!(heard(&down), Down::Hello { .. }));

    conn.take(Up::Watch);
    assert!(matches!(heard(&down), Down::Briefs { .. }));

    conn.take(Up::Create {
        tag: 1,
        profile: "default".into(),
        directory: String::new(),
        shells: Vec::new(),
        auto: false,
        model: None,
        effort: None,
        archived: false,
    });
    let root = loop {
        if let Down::Created { tag: 1, session } = heard(&down) {
            break session;
        }
    };

    // Write one turn so the session is saved on disk before forking/archiving.
    conn.take(Up::Prompt {
        tag: 2,
        session: root.clone(),
        key: 1,
        text: "hi".into(),
        load: Vec::new(),
        files: Vec::new(),
    });
    loop {
        if let Down::Briefs { briefs } = heard(&down)
            && briefs
                .iter()
                .any(|b| b.id == root && b.turns == 1 && b.phase.is_none())
        {
            break;
        }
    }

    // Fork: Down::Briefs for the copy MUST arrive before Down::Created.
    conn.take(Up::Fork {
        tag: 3,
        session: root.clone(),
        archived: false,
    });
    let mut saw_briefs_for = Vec::new();
    let copy = loop {
        match heard(&down) {
            Down::Briefs { briefs } => {
                saw_briefs_for.extend(briefs.into_iter().map(|b| b.id));
            }
            Down::Created { tag: 3, session } => break session,
            _ => {}
        }
    };
    assert!(
        saw_briefs_for.contains(&copy),
        "Down::Created arrived before Down::Briefs for forked session {copy}: saw {saw_briefs_for:?}"
    );

    // Archive and restore: Down::Briefs for the restored session MUST arrive before Down::Done.
    conn.take(Up::Archive {
        tag: 4,
        session: root.clone(),
    });
    let mut saw_put_away = false;
    for _ in 0..MESSAGES {
        match heard(&down) {
            Down::Briefs { briefs } => {
                saw_put_away |= briefs.iter().any(|b| b.id == root && b.archived);
            }
            Down::Done { tag: 4 } => break,
            _ => {}
        }
    }
    assert!(
        saw_put_away,
        "Down::Done arrived before Down::Briefs for put-away session {root}"
    );

    conn.take(Up::Restore {
        tag: 5,
        session: root.clone(),
    });
    let mut saw_restored_brief = false;
    for _ in 0..MESSAGES {
        match heard(&down) {
            Down::Briefs { briefs } => {
                if briefs.iter().any(|b| b.id == root && !b.archived) {
                    saw_restored_brief = true;
                }
            }
            Down::Done { tag: 5 } => break,
            _ => {}
        }
    }
    assert!(
        saw_restored_brief,
        "Down::Done arrived before Down::Briefs for restored session {root}"
    );

    inbox.send(Post::Close).unwrap();
    lh_testkit::joined(thread);
}

/// A client asks which models the owner's configuration offers, and gets
/// the names as the file writes them, not sorted.
#[test]
fn models_answers_the_names_the_configuration_writes_in_order() {
    let dir = Dir::new();
    let root = dir.0.path().join("sessions");
    lh_host::file::create_dir(&root).unwrap();

    // Written by hand: `serde_json` would sort the keys, and the test is
    // about the order the file itself holds.
    let config = dir.0.path().join("config.yaml");
    let endpoint = "https://provider.invalid/x";
    std::fs::write(
        &config,
        format!(
            "models:\n  small: {{id: small-model, provider: {{endpoint: {endpoint}}}}}\n  big: {{id: big-model, provider: {{endpoint: {endpoint}}}}}\n\
             profiles:\n  parent: {{model: {{id: big-model, provider: {{endpoint: {endpoint}}}}}}}\n"
        ),
    )
    .unwrap();

    let clock = lh_host::clock::Clock::test(None);
    let host = lh_daemon::sessions::Host::new(&config, clock.clone());
    let (registry, posts) = Registry::new(root, host, 8);
    let inbox = registry.inbox();
    let thread = std::thread::spawn(move || registry.run(posts, || clock.moment()));

    let house = House::new(String::new(), Journal::default());
    let (send, down) = channel();
    let mut conn = Connection::new(inbox.clone(), house, send.into());
    conn.take(Up::Hello {
        attended: false,
        version: VERSION,
        client: CLIENT.into(),
        build: String::new(),
    });
    assert!(matches!(heard(&down), Down::Hello { .. }));

    conn.take(Up::Models { tag: 9 });
    let Down::Models { tag: 9, models } = heard(&down) else {
        panic!("no models answer for the tag asked");
    };
    assert_eq!(models, vec!["small".to_owned(), "big".to_owned()]);

    inbox.send(Post::Close).unwrap();
    lh_testkit::joined(thread);
}
