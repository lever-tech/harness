// The inventory commands use the same controlling-terminal fixture as attach.
#[test]
fn attach_accepts_a_unique_beginning_of_an_id() {
    let provider = Peer::start(vec![]);
    let (root, mut owner, connection) = super::sessions::inventory(&provider, &["alpha001"]);
    let mut tty = Pty::attach(root.path(), &owner.state, Some("alph"));
    assert_eq!(tty.session(&owner.state), "alpha001");
    tty.quit();
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn an_ambiguous_session_is_said_before_terminal_modes_change() {
    let provider = Peer::start(vec![]);
    let (root, mut owner, connection) =
        super::sessions::inventory(&provider, &["alpha001", "alpha002"]);
    let mut tty = Pty::attach(root.path(), &owner.state, Some("alph"));
    tty.until("ambiguous-session exit", |tty| {
        tty.child.try_wait().unwrap().is_some()
    });
    tty.read();
    let output = String::from_utf8_lossy(&tty.output);
    assert!(
        output.contains("SessionAmbiguous") && output.contains("alpha001, alpha002"),
        "{output}"
    );
    assert!(!tty.output.contains(&0x1b), "{output}");
    assert_eq!(
        modes(&tty.master).c_lflag & !libc::PENDIN,
        tty.before.c_lflag & !libc::PENDIN
    );
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

/// Waits for the registry, not only the actor, to know the state next will select.
fn waiting_brief(
    connection: &mut lh_daemon::client::Connection,
    id: &str,
    ready: impl Fn(&lh_session::roster::Brief) -> bool,
) {
    connection.send(&Up::Watch).unwrap();
    loop {
        if let Down::Briefs { briefs } = daemon::next(connection)
            && briefs.iter().any(|brief| brief.id == id && ready(brief))
        {
            return;
        }
    }
}

fn send_prompt(connection: &mut lh_daemon::client::Connection, session: &str, key: u64) {
    connection
        .send(&Up::Prompt {
            session: session.into(),
            key,
            text: "go".into(),
        })
        .unwrap();
}

#[test]
fn next_opens_an_asking_session_before_an_unseen_completion() {
    let provider = Peer::start(vec![
        response(&chat(None)),
        response(&chat(Some(json!([call(0, "question", "printf asks")])))),
    ]);
    let root = fixture(&provider);
    let config_path = root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["profiles"]["fixture"]
        .as_object_mut()
        .unwrap()
        .remove("policy");
    write(&config_path, config);
    let (mut owner, mut connection) = Owner::start(root.path());
    let completed = daemon::create(&mut connection, false, true);
    send_prompt(&mut connection, &completed, 1);
    assert_eq!(
        daemon::done(&connection, &mut lh_session::protocol::Mirror::new(16)),
        lh_session::record::Outcome::Completed
    );
    let asking = daemon::create(&mut connection, false, true);
    send_prompt(&mut connection, &asking, 2);
    waiting_brief(&mut connection, &asking, |brief| {
        brief.attention() == lh_session::roster::Attention::Asking
    });

    let mut tty = Pty::command(root.path(), &owner.state, "next", None, &[]);
    assert_eq!(tty.session(&owner.state), asking);
    tty.shown(ANSWERS);
    tty.send(b"\x1b");
    tty.shown("alt+] answer");
    tty.quit();
    assert!(owner.alive());
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 2);
}

#[test]
fn next_opens_a_failed_session_before_an_unseen_completion() {
    let provider = Peer::start(vec![
        response(&chat(None)),
        b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
    ]);
    let root = fixture(&provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    let completed = daemon::create(&mut connection, false, true);
    send_prompt(&mut connection, &completed, 1);
    assert_eq!(
        daemon::done(&connection, &mut lh_session::protocol::Mirror::new(16)),
        lh_session::record::Outcome::Completed
    );
    let failed = daemon::create(&mut connection, false, true);
    send_prompt(&mut connection, &failed, 2);
    assert_eq!(
        daemon::done(&connection, &mut lh_session::protocol::Mirror::new(16)),
        lh_session::record::Outcome::Failed
    );
    waiting_brief(&mut connection, &failed, |brief| {
        brief.attention() == lh_session::roster::Attention::Failed
    });

    let mut tty = Pty::command(root.path(), &owner.state, "next", None, &[]);
    assert_eq!(tty.session(&owner.state), failed);
    tty.quit();
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 2);
}

#[test]
fn next_opens_an_unseen_completion_and_skips_it_after_it_is_seen() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = fixture(&provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    let completed = daemon::create(&mut connection, false, true);
    send_prompt(&mut connection, &completed, 1);
    assert_eq!(
        daemon::done(&connection, &mut lh_session::protocol::Mirror::new(16)),
        lh_session::record::Outcome::Completed
    );
    waiting_brief(&mut connection, &completed, |brief| {
        brief.attention() == lh_session::roster::Attention::Unseen
    });

    let mut tty = Pty::command(root.path(), &owner.state, "next", None, &[]);
    assert_eq!(tty.session(&owner.state), completed);
    tty.shown("finished");
    lh_testkit::advance(root.path(), Duration::from_secs(2));
    tty.send(b"x");
    tty.shown("x");
    tty.quit();
    waiting_brief(&mut connection, &completed, |brief| {
        brief.attention() == lh_session::roster::Attention::Idle
    });
    let output =
        super::command::output(crate::lh(root.path()).args(["next", "--state-dir", "daemon"]));
    lh_testkit::succeeded(&output);
    assert_eq!(output.stdout, b"no session needs you\n");
    assert!(output.stderr.is_empty());
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn next_with_only_idle_or_running_sessions_leaves_terminal_modes_alone() {
    let (started, arrived) = mpsc::channel();
    let (release, waiting) = mpsc::channel();
    let provider = Peer::serve(1, move |_, stream| {
        started.send(()).unwrap();
        waiting.recv_timeout(HANG).unwrap();
        stream.write_all(&response(&chat(None))).unwrap();
    });
    let root = fixture(&provider);
    let (mut owner, mut connection) = Owner::start(root.path());
    daemon::create(&mut connection, false, true);
    let running = daemon::create(&mut connection, false, true);
    send_prompt(&mut connection, &running, 1);
    arrived.recv_timeout(HANG).unwrap();
    waiting_brief(&mut connection, &running, |brief| {
        brief.attention() == lh_session::roster::Attention::Running
    });

    let output =
        super::command::output(crate::lh(root.path()).args(["next", "--state-dir", "daemon"]));
    lh_testkit::succeeded(&output);
    assert_eq!(output.stdout, b"no session needs you\n");
    assert!(output.stderr.is_empty());
    let mut tty = Pty::command(root.path(), &owner.state, "next", None, &[]);
    tty.until("no attention exit", |tty| {
        tty.child.try_wait().unwrap().is_some()
    });
    tty.read();
    assert!(!tty.output.contains(&0x1b), "{:?}", tty.output);
    assert!(String::from_utf8_lossy(&tty.output).contains("no session needs you"));
    let after = modes(&tty.master);
    assert_eq!(
        after.c_lflag & !libc::PENDIN,
        tty.before.c_lflag & !libc::PENDIN
    );
    assert_eq!(after.c_iflag, tty.before.c_iflag);
    assert_eq!(after.c_oflag, tty.before.c_oflag);
    assert_eq!(after.c_cflag, tty.before.c_cflag);
    assert_eq!(after.c_cc, tty.before.c_cc);
    release.send(()).unwrap();
    assert_eq!(
        daemon::done(&connection, &mut lh_session::protocol::Mirror::new(16)),
        lh_session::record::Outcome::Completed
    );
    drop(connection);
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}
