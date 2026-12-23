use lh_client::{
    mirror::{Mirror, WantStep},
    protocol::{Down, Event, Up, VERSION},
    record::Record,
};
use lh_daemon::{
    client,
    journal::Journal,
    log,
    registry::Post,
    socket::{Client, Server},
};
use lh_host::clock::Clock;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, net::UnixStream},
    },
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
        Down::Hello {
            version: VERSION,
            ..
        }
    ));
}

fn mirror_page(
    client: &mut Client,
    session: &str,
    mirror: &mut Mirror,
) -> BTreeMap<u64, Arc<Record>> {
    let mut read = BTreeMap::new();
    let mut tag = 0;
    while let WantStep::Send(Up::Read { before, limit, .. }) = mirror.want(&mut tag, true) {
        client
            .send(&Up::Read {
                tag: 2,
                session: session.into(),
                before,
                limit,
            })
            .unwrap();
        loop {
            match client.receive().unwrap().unwrap() {
                Down::Page { from, records, .. } => {
                    for (offset, record) in records.iter().enumerate() {
                        read.insert(from + offset as u64, record.clone());
                    }
                    mirror.page(tag, from, records, None, 0);
                    break;
                }
                Down::Event { event, .. } => {
                    mirror.apply(event, None, 0, 0);
                }
                other => panic!("wanted page, got {other:?}"),
            }
        }
    }
    read
}

fn done(client: &mut Client, mirror: &mut Mirror) {
    loop {
        let event = match client.receive().unwrap().unwrap() {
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
            model: None,
            effort: None,
            archived: false,
        })
        .unwrap();
    let Down::Created { session, .. } = client.receive().unwrap().unwrap() else {
        panic!("created")
    };
    client
        .send(&Up::Subscribe {
            session: session.clone(),
            after: None,
        })
        .unwrap();
    client
        .send(&Up::Prompt {
            tag: 10,
            session: session.clone(),
            key: 1,
            text: "first".into(),
            load: Vec::new(),
            files: Vec::new(),
        })
        .unwrap();
    let mut mirror = Mirror::new("s");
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
            mail: lh_daemon::actor::Mail::Subscribe {
                after: None,
                view: send.into(),
            },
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
            after: None,
        })
        .unwrap();
    let Down::Event {
        event: head @ Event::Head { .. },
        ..
    } = client.receive().unwrap().unwrap()
    else {
        panic!("head")
    };
    mirror.apply(head, None, 0, 0);
    assert!(mirror.history().next() > before);
    assert_eq!(mirror.glance.turns, 2);
    let read = mirror_page(&mut client, &session, &mut mirror);
    assert_eq!(mirror.history().first(), 0);
    let expected =
        log::read(&lh_host::file::Directory::open(&dir.0.path().join(&session)).unwrap()).unwrap();
    let mut owner = Mirror::new("s");
    owner.apply(
        Event::Head {
            next: 0,
            glance: Box::default(),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
        None,
        0,
        0,
    );
    assert_eq!(
        serde_json::to_value(read.values().collect::<Vec<_>>()).unwrap(),
        serde_json::to_value(&expected).unwrap(),
    );
    for (seq, record) in expected.into_iter().enumerate() {
        owner.apply(
            Event::Record {
                seq: seq as u64,
                record: Arc::new(record),
            },
            None,
            0,
            0,
        );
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
    // The owner says this host's home over the socket, which a view shows as
    // `~`; a mirror folded from the log's own records never holds it.
    assert_eq!(
        mirror.glance.home,
        std::env::var_os("HOME").map(std::path::PathBuf::from)
    );
    let mut sent = mirror.glance.clone();
    sent.home = None;
    assert_eq!(sent, owner.glance);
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
        Down::Hello {
            version: VERSION,
            ..
        }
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

    // The one over is greeted for itself, and told why in place of a
    // greeting.
    let path = server.path().to_owned();
    let refused = thread::scope(|scope| {
        let greeting = scope.spawn(|| client::open(&path, false));

        // The accept waits on readiness first, as the owner's own loop does.
        let mut listener = libc::pollfd {
            fd: server.fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd over a listener this test owns.
        let ready = unsafe { libc::poll(&mut listener, 1, lh_testkit::HANG.as_millis() as _) };
        assert_eq!(ready, 1);

        assert_eq!(
            server.accept(registry.clone()).err().unwrap().name(),
            "ConnectionCapacity"
        );
        greeting.join().unwrap().err().unwrap()
    });
    assert_eq!(refused.name(), "DaemonRefused");
    assert!(refused.report(false).contains("ConnectionCapacity"));

    // The same one over, read as it comes over the socket: one frame, then
    // the close.
    let mut overflow = Client::connect(server.path(), lh_testkit::HANG).unwrap();
    assert_eq!(
        server.accept(registry.clone()).err().unwrap().name(),
        "ConnectionCapacity"
    );
    let Down::Failed { tag: 0, error } = overflow.receive().unwrap().unwrap() else {
        panic!("a refusal")
    };
    assert_eq!(error.code, "ConnectionCapacity");

    peers.pop();
    let _replacement = Client::connect(server.path(), lh_testkit::HANG).unwrap();
    peers.push(server.accept(registry).unwrap());
}

/// A line that breaks the protocol is closed on without an answer, so the
/// journal is the one place its reason survives.
#[test]
fn a_client_line_that_breaks_the_protocol_is_kept_as_a_fault() {
    let dir = Dir::new();
    let server = Server::bind(
        &dir.0.path().join("socket"),
        String::new(),
        Journal::open(&dir.0, Clock::test(None)),
    )
    .unwrap();
    let (registry, _posts) = channel();

    // A line that is no message at all, from a client that never said which
    // one it was: it is closed on, and told nothing.
    let mut unknown = UnixStream::connect(server.path()).unwrap();
    unknown.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
    let _unspoken = server.accept(registry.clone()).unwrap();
    unknown.write_all(b"{\"type\":\"nonsense\"}\n").unwrap();
    assert_eq!(unknown.read(&mut [0]).unwrap(), 0);

    // A line cut off by the close of a client that did say, after the
    // greeting it was owed, so no write of the owner's fails first.
    let mut cut = UnixStream::connect(server.path()).unwrap();
    cut.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
    let _greeted = server.accept(registry).unwrap();
    let said = json!({"type": "hello", "version": VERSION, "client": CLIENT});
    cut.write_all(format!("{said}\n").as_bytes()).unwrap();

    let mut greeting = Vec::new();
    let mut byte = [0];
    while !greeting.ends_with(b"\n") {
        cut.read_exact(&mut byte).unwrap();
        greeting.push(byte[0]);
    }
    assert!(matches!(
        serde_json::from_slice(&greeting),
        Ok(Down::Hello {
            version: VERSION,
            ..
        })
    ));
    cut.write_all(b"{\"type\":").unwrap();
    drop(cut);

    let entries = || -> Vec<Value> {
        let kept = fs::read_to_string(dir.0.path().join("journal.jsonl")).unwrap_or_default();
        let lines = kept.lines();

        lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    assert!(
        lh_testkit::until(|| entries().len() == 2),
        "both faults kept"
    );

    let kept = entries();
    assert_eq!(kept[0]["client"], "(unidentified)");
    assert_eq!(kept[0]["fault"], "InvalidMessage");
    assert_eq!(kept[1]["client"], CLIENT);
    assert_eq!(kept[1]["fault"], "IncompleteLine");
}

#[test]
fn client_reads_daemon_config_path_from_hello() {
    let dir = Dir::new();
    let registry = daemon(&dir, 8);
    let server = Server::bind(
        &dir.0.path().join("socket"),
        String::new(),
        Journal::default(),
    )
    .unwrap();
    server.set_config("/tmp/lh-test-config.yaml");

    let sock = server.path().to_owned();
    let (conn, peer) = thread::scope(|scope| {
        let opening = scope.spawn(|| client::open(&sock, false).unwrap());
        let mut listener = libc::pollfd {
            fd: server.fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized pollfd over a listener this test owns.
        let ready = unsafe { libc::poll(&mut listener, 1, lh_testkit::HANG.as_millis() as _) };
        assert_eq!(ready, 1);

        let peer = server.accept(registry).unwrap();
        let conn = opening.join().unwrap();
        (conn, peer)
    });
    assert_eq!(conn.config(), Some("/tmp/lh-test-config.yaml"));
    drop(conn);
    drop(peer);
}
