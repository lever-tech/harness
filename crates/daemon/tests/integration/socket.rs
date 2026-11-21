use lh_daemon::{
    connection::PAGE_RECORDS,
    journal::Journal,
    log,
    registry::Post,
    socket::{Client, Server},
};
use lh_session::{
    protocol::{Down, Event, Mirror, Up, VERSION, Want},
    record::Record,
};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    sync::{Arc, mpsc::channel},
    thread,
};

use super::common::*;

fn hello(client: &mut Client) {
    client
        .send(&Up::Hello {
            attended: false,
            version: VERSION,
            client: CLIENT.into(),
            build: String::new(),
        })
        .unwrap();
    assert!(matches!(
        client.receive().unwrap().unwrap(),
        Down::Hello { version: VERSION }
    ));
}

fn mirror_page(
    client: &mut Client,
    session: &str,
    mirror: &mut Mirror,
) -> BTreeMap<u64, Arc<Record>> {
    let mut read = BTreeMap::new();
    while let Some(Want::Read { from, limit }) = mirror.want(true) {
        client
            .send(&Up::Read {
                tag: 2,
                session: session.into(),
                from,
                limit,
            })
            .unwrap();
        loop {
            match client.receive().unwrap().unwrap() {
                Down::Page { from, records, .. } => {
                    for (offset, record) in records.iter().enumerate() {
                        read.insert(from + offset as u64, record.clone());
                    }
                    mirror.page(from, records);
                    break;
                }
                Down::Event { event, .. } => mirror.apply(event),
                other => panic!("wanted page, got {other:?}"),
            }
        }
    }
    read
}

fn done(client: &mut Client, mirror: &mut Mirror) {
    loop {
        let Down::Event { event, .. } = client.receive().unwrap().unwrap() else {
            panic!("event")
        };
        let done = matches!(&event, Event::Record { record, .. } if matches!(record.as_ref(), Record::Done(_)));
        mirror.apply(event);
        if done {
            break;
        }
    }
}

#[test]
fn a_real_socket_mirror_reconnects_and_finishes_with_the_owners_history() {
    let dir = Dir::new();
    let registry = daemon(&dir, 8);
    let server = Server::bind(
        &dir.0.path().join("socket"),
        String::new(),
        Journal::default(),
    )
    .unwrap();
    assert_eq!(
        fs::metadata(server.path().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o700
    );
    assert_eq!(
        fs::metadata(server.path()).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    let mut client = Client::connect(server.path(), lh_testkit::HANG).unwrap();
    let peer = server.accept(registry.clone()).unwrap();
    hello(&mut client);
    client
        .send(&Up::Create {
            auto: false,
            tag: 1,
            profile: "default".into(),
            directory: String::new(),
            shells: Vec::new(),
        })
        .unwrap();
    let Down::Created { session, .. } = client.receive().unwrap().unwrap() else {
        panic!("created")
    };
    client
        .send(&Up::Subscribe {
            session: session.clone(),
        })
        .unwrap();
    client
        .send(&Up::Prompt {
            session: session.clone(),
            key: 1,
            text: "first".into(),
            load: Vec::new(),
        })
        .unwrap();
    let mut mirror = Mirror::new(PAGE_RECORDS);
    done(&mut client, &mut mirror);
    mirror_page(&mut client, &session, &mut mirror);
    assert_eq!(mirror.glance.turns, 1);
    let before = mirror.history().next();
    drop(peer);
    assert!(client.send(&Up::Watch).is_err() || client.receive().unwrap().is_none());
    drop(client);

    // Work accepted while this client is absent still runs to completion.
    let (send, events) = channel();
    registry
        .send(Post::Mail {
            id: session.clone(),
            mail: lh_daemon::actor::Mail::Subscribe(send.into()),
        })
        .ok()
        .unwrap();
    registry
        .send(Post::Mail {
            id: session.clone(),
            mail: prompt(2, "while absent"),
        })
        .ok()
        .unwrap();
    loop {
        if matches!(heard(&events), Event::Record { record, .. } if matches!(record.as_ref(), Record::Done(_)))
        {
            break;
        }
    }

    let mut client = Client::connect(server.path(), lh_testkit::HANG).unwrap();
    let peer = server.accept(registry.clone()).unwrap();
    hello(&mut client);
    client
        .send(&Up::Subscribe {
            session: session.clone(),
        })
        .unwrap();
    let Down::Event {
        event: head @ Event::Head { .. },
        ..
    } = client.receive().unwrap().unwrap()
    else {
        panic!("head")
    };
    mirror.apply(head);
    assert!(mirror.history().next() > before);
    assert_eq!(mirror.glance.turns, 2);
    let read = mirror_page(&mut client, &session, &mut mirror);
    assert_eq!(mirror.history().first(), 0);
    let expected =
        log::read(&lh_host::file::Directory::open(&dir.0.path().join(&session)).unwrap()).unwrap();
    let mut owner = Mirror::new(PAGE_RECORDS);
    owner.apply(Event::Head {
        next: 0,
        glance: Box::default(),
        status: None,
    });
    assert_eq!(
        serde_json::to_value(read.values().collect::<Vec<_>>()).unwrap(),
        serde_json::to_value(&expected).unwrap(),
    );
    for (seq, record) in expected.into_iter().enumerate() {
        owner.apply(Event::Record {
            seq: seq as u64,
            record: Arc::new(record),
        });
    }
    assert_eq!(
        mirror
            .history()
            .nodes()
            .iter()
            .map(|node| node.id)
            .collect::<Vec<_>>(),
        owner
            .history()
            .nodes()
            .iter()
            .map(|node| node.id)
            .collect::<Vec<_>>()
    );
    assert_eq!(mirror.glance, owner.glance);
    drop(peer);
    drop(client);
    registry.send(Post::Close).ok().unwrap();
}

#[test]
fn wrong_hello_is_answered_before_the_server_closes_and_malformed_json_closes() {
    let dir = Dir::new();
    let server = Server::bind(
        &dir.0.path().join("socket"),
        String::new(),
        Journal::default(),
    )
    .unwrap();
    let (registry, _posts) = channel();
    let mut client = Client::connect(server.path(), lh_testkit::HANG).unwrap();
    let peer = server.accept(registry.clone()).unwrap();
    client
        .send(&Up::Hello {
            attended: false,
            version: VERSION + 1,
            client: CLIENT.into(),
            build: String::new(),
        })
        .unwrap();
    assert!(matches!(
        client.receive().unwrap().unwrap(),
        Down::Hello { version: VERSION }
    ));
    assert!(client.receive().unwrap().is_none());
    drop(peer);
    let mut raw = UnixStream::connect(server.path()).unwrap();
    let peer = server.accept(registry).unwrap();
    raw.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
    raw.write_all(b"not json\n").unwrap();
    use std::io::Read;
    let mut byte = [0];
    assert_eq!(raw.read(&mut byte).unwrap(), 0);
    drop(peer);
}

#[test]
fn bind_reuses_stale_sockets_but_never_live_or_unsafe_names() {
    let dir = Dir::new();
    let path = dir.0.path().join("socket");
    let server = Server::bind(&path, String::new(), Journal::default()).unwrap();
    assert!(Server::bind(&path, String::new(), Journal::default()).is_err());
    let socket = server.path().to_owned();
    drop(server);
    assert!(!socket.exists());
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let server = Server::bind(&path, String::new(), Journal::default()).unwrap();
    assert_eq!(
        fs::metadata(server.path()).unwrap().permissions().mode() & 0o7777,
        0o600
    );
    drop(server);
    fs::write(&socket, "keep").unwrap();
    assert!(Server::bind(&path, String::new(), Journal::default()).is_err());
    assert_eq!(fs::read_to_string(&socket).unwrap(), "keep");
    fs::remove_file(&socket).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Server::bind(&path, String::new(), Journal::default()).is_err());
}

#[test]
fn dropping_a_peer_wakes_and_joins_its_idle_reader_and_writer() {
    let dir = Dir::new();
    let server = Server::bind(
        &dir.0.path().join("socket"),
        String::new(),
        Journal::default(),
    )
    .unwrap();
    let (registry, _posts) = channel();
    let _client = Client::connect(server.path(), lh_testkit::HANG).unwrap();
    let peer = server.accept(registry).unwrap();
    let (done, joined) = channel();
    thread::spawn(move || {
        drop(peer);
        done.send(()).unwrap();
    });
    heard(&joined);
}

/// The owner waits in `poll` beside what else may wake it, so an accept
/// must never be where it waits.
#[test]
fn an_accept_with_nobody_there_says_so_at_once() {
    let dir = Dir::new();
    let server = Server::bind(
        &dir.0.path().join("socket"),
        String::new(),
        Journal::default(),
    )
    .unwrap();
    let (registry, _posts) = channel();

    let error = server.accept(registry).err().unwrap();
    let nobody = lh_core::error::Fact::Os(libc::EAGAIN);

    assert!(error.facts().contains(&nobody), "{}", error.report(false));
}

#[test]
fn server_admission_refuses_one_over_and_drop_releases_its_slot() {
    let dir = Dir::new();
    let server = Server::bind(
        &dir.0.path().join("socket"),
        String::new(),
        Journal::default(),
    )
    .unwrap();
    let (registry, _posts) = channel();
    let mut clients = Vec::new();
    let mut peers = Vec::new();
    for _ in 0..lh_daemon::socket::CONNECTIONS {
        clients.push(Client::connect(server.path(), lh_testkit::HANG).unwrap());
        peers.push(server.accept(registry.clone()).unwrap());
    }
    let _overflow = Client::connect(server.path(), lh_testkit::HANG).unwrap();
    assert_eq!(
        server.accept(registry.clone()).err().unwrap().name(),
        "ConnectionCapacity"
    );
    peers.pop();
    let _replacement = Client::connect(server.path(), lh_testkit::HANG).unwrap();
    peers.push(server.accept(registry).unwrap());
}
