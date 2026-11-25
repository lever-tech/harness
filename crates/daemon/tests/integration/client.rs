//! Blocking delivery preserves bursts; closing an attachment cancels its reader.
use lh_daemon::client;
use lh_session::protocol::{Down, Up, VERSION};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, net::UnixListener},
    },
    sync::mpsc,
    thread,
};

#[test]
fn greeting_version_is_checked_and_drop_interrupts_a_partial_frame() {
    let root = lh_testkit::tempdir();
    let path = root.path().join("client.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let (sent, received) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(matches!(
            serde_json::from_str::<Up>(&line).unwrap(),
            Up::Hello {
                version: VERSION,
                ..
            }
        ));
        writeln!(
            stream,
            "{}",
            serde_json::to_string(&Down::Hello {
                version: VERSION,
                config: None
            })
            .unwrap()
        )
        .unwrap();
        stream.write_all(b"{\"type\":").unwrap();
        sent.send(()).unwrap();
        line.clear();
        assert_eq!(reader.read_line(&mut line).unwrap(), 0);
    });
    let connection = client::open(&path, false).unwrap();
    received.recv_timeout(lh_testkit::HANG).unwrap();
    drop(connection);
    lh_testkit::joined(peer);
    fs::remove_file(&path).unwrap();

    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        // A later version says more than this one knows of.
        let version = VERSION + 1;
        writeln!(
            stream,
            r#"{{"type":"hello","version":{version},"novel":true}}"#
        )
        .unwrap();
    });
    let error = client::open(&path, false).err().unwrap();
    assert_eq!(error.name(), "ProtocolVersion");
    assert!(error.report(false).contains("another version"));
    lh_testkit::joined(peer);
}

#[test]
fn each_complete_message_wakes_and_eof_closes_the_channel() {
    let root = lh_testkit::tempdir();
    let path = root.path().join("client.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let (release, wait) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        writeln!(
            stream,
            "{}",
            serde_json::to_string(&Down::Hello {
                version: VERSION,
                config: None
            })
            .unwrap()
        )
        .unwrap();
        wait.recv_timeout(lh_testkit::HANG).unwrap();
        stream
            .write_all(b"{\"type\":\"briefs\",\"briefs\":[]}")
            .unwrap();
        stream.write_all(b"\n").unwrap();
    });
    let connection = client::open(&path, false).unwrap();
    release.send(()).unwrap();
    let mut fd = libc::pollfd {
        fd: connection.wake_fd().as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(
        // SAFETY: one live descriptor and initialized poll storage.
        unsafe { libc::poll(&mut fd, 1, lh_testkit::HANG.as_millis() as _) },
        1
    );
    let mut byte = [0u8];
    // SAFETY: a live nonblocking read end and writable one-byte storage.
    assert_eq!(unsafe { libc::read(fd.fd, byte.as_mut_ptr().cast(), 1) }, 1);
    assert!(matches!(
        connection.events.recv_timeout(lh_testkit::HANG).unwrap(),
        Down::Briefs { .. }
    ));
    assert!(connection.events.recv_timeout(lh_testkit::HANG).is_err());
    lh_testkit::joined(peer);
}

// The peer writes the entire burst before the consumer starts. It remains
// connected and answers a later request, rather than mistaking backpressure
// for a broken attachment.
fn burst(path: &std::path::Path) -> (std::sync::mpsc::Receiver<()>, thread::JoinHandle<()>) {
    let listener = UnixListener::bind(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    let (sent, observed) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        stream.set_write_timeout(Some(lh_testkit::HANG)).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        writeln!(
            stream,
            "{}",
            serde_json::to_string(&Down::Hello {
                version: VERSION,
                config: None
            })
            .unwrap()
        )
        .unwrap();
        let mut bytes = Vec::new();
        for tag in 0..100 {
            writeln!(
                &mut bytes,
                "{}",
                serde_json::to_string(&Down::Failed {
                    tag,
                    error: lh_session::protocol::WireError::from(&lh_core::Error::new("test"))
                })
                .unwrap()
            )
            .unwrap();
        }
        stream.write_all(&bytes).unwrap();
        sent.send(()).unwrap();

        line.clear();
        if reader.read_line(&mut line).unwrap() != 0 {
            assert!(matches!(
                serde_json::from_str::<Up>(&line).unwrap(),
                Up::Watch
            ));
            stream
                .write_all(b"{\"type\":\"briefs\",\"briefs\":[]}\n")
                .unwrap();
            line.clear();
            assert_eq!(reader.read_line(&mut line).unwrap(), 0);
        }
    });
    (observed, peer)
}

fn wakes(connection: &client::Connection, count: usize) {
    let mut received = 0;
    while received < count {
        let mut fd = libc::pollfd {
            fd: connection.wake_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            // SAFETY: one live descriptor and initialized poll storage.
            unsafe { libc::poll(&mut fd, 1, lh_testkit::HANG.as_millis() as _) },
            1
        );
        let mut bytes = [0u8; client::QUEUE];
        // SAFETY: a live pipe read end and an in-bounds writable byte slice.
        let read = unsafe {
            libc::read(
                fd.fd,
                bytes.as_mut_ptr().cast(),
                (count - received).min(bytes.len()),
            )
        };
        assert!(read > 0, "reader disconnected before filling the queue");
        received += read as usize;
    }
}

#[test]
fn a_consumer_one_hundred_messages_behind_loses_nothing_and_stays_connected() {
    let root = lh_testkit::tempdir();
    let path = root.path().join("client.sock");
    let (sent, peer) = burst(&path);
    let mut connection = client::open(&path, false).unwrap();
    sent.recv_timeout(lh_testkit::HANG).unwrap();
    wakes(&connection, client::QUEUE);

    for expected in 0..100 {
        assert!(
            matches!(connection.events.recv_timeout(lh_testkit::HANG).unwrap(), Down::Failed { tag, .. } if tag == expected)
        );
    }
    connection.send(&Up::Watch).unwrap();
    assert!(matches!(
        connection.events.recv_timeout(lh_testkit::HANG).unwrap(),
        Down::Briefs { .. }
    ));
    drop(connection);
    lh_testkit::joined(peer);
}

#[test]
fn dropping_a_connection_with_a_full_queue_returns_without_waiting_for_a_consumer() {
    let root = lh_testkit::tempdir();
    let path = root.path().join("client.sock");
    let (sent, peer) = burst(&path);
    let connection = client::open(&path, false).unwrap();
    sent.recv_timeout(lh_testkit::HANG).unwrap();
    wakes(&connection, client::QUEUE);

    let (finished, observed) = mpsc::channel();
    let dropping = thread::spawn(move || {
        drop(connection);
        finished.send(()).unwrap();
    });
    observed
        .recv_timeout(lh_testkit::HANG)
        .expect("Drop waited on the full queue");
    lh_testkit::joined(dropping);
    lh_testkit::joined(peer);
}

#[test]
fn a_zero_startup_budget_never_launches_a_process() {
    let root = lh_testkit::tempdir();
    let state = root.path().join("not-created");
    let launch = client::Launch {
        program: "not-executed".into(),
        config: None,
        wait: std::time::Duration::ZERO,
        attended: false,
        client: None,
        build: String::new(),
    };
    assert_eq!(
        client::connect_or_start_with(&state, &launch)
            .err()
            .unwrap()
            .name(),
        "DaemonStartupTimeout"
    );
    assert!(!state.exists());
}
