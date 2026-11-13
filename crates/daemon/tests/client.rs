//! The reader owns partial frames; socket and wake failures end its channel.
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
            serde_json::to_string(&Down::Hello { version: VERSION }).unwrap()
        )
        .unwrap();
        stream.write_all(b"{\"type\":").unwrap();
        sent.send(()).unwrap();
        line.clear();
        assert_eq!(reader.read_line(&mut line).unwrap(), 0);
    });
    let connection = client::open(&path).unwrap();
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
        writeln!(
            stream,
            "{}",
            serde_json::to_string(&Down::Hello {
                version: VERSION + 1
            })
            .unwrap()
        )
        .unwrap();
    });
    assert_eq!(client::open(&path).err().unwrap().name(), "ProtocolVersion");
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
            serde_json::to_string(&Down::Hello { version: VERSION }).unwrap()
        )
        .unwrap();
        wait.recv_timeout(lh_testkit::HANG).unwrap();
        stream
            .write_all(b"{\"type\":\"briefs\",\"briefs\":[]}")
            .unwrap();
        stream.write_all(b"\n").unwrap();
    });
    let connection = client::open(&path).unwrap();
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

#[test]
fn a_full_client_queue_closes_without_blocking_its_reader_or_drop() {
    let root = lh_testkit::tempdir();
    let path = root.path().join("client.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let (closed, observed) = mpsc::channel();
    let peer = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(lh_testkit::HANG)).unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        writeln!(
            stream,
            "{}",
            serde_json::to_string(&Down::Hello { version: VERSION }).unwrap()
        )
        .unwrap();
        for _ in 0..=client::QUEUE {
            stream
                .write_all(b"{\"type\":\"briefs\",\"briefs\":[]}\n")
                .unwrap();
        }
        line.clear();
        assert_eq!(reader.read_line(&mut line).unwrap(), 0);
        closed.send(()).unwrap();
    });
    let connection = client::open(&path).unwrap();
    // Do not consume until the peer sees the reader's overflow disconnection.
    observed.recv_timeout(lh_testkit::HANG).unwrap();
    assert_eq!(connection.events.iter().count(), client::QUEUE);
    drop(connection);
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
