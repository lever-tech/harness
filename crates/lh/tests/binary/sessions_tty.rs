// The next command shares attach's controlling-terminal fixture.
#[test]
fn next_without_attention_exits_without_terminal_modes() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let (owner, mut connection) = Owner::start(root.path());
    daemon::create(&mut connection, false);
    let mut tty = Pty::command(root.path(), &owner.state, "next", &[], &[]);
    let mut status = None;
    tty.until("no attention exit", |tty| {
        status = tty.child.try_wait().unwrap();
        status.is_some()
    });
    tty.read();
    assert_eq!(status.unwrap().code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&tty.output),
        "no session needs you\r\n"
    );
    let after = modes(&tty.master);
    assert_eq!(
        after.c_lflag & !libc::PENDIN,
        tty.before.c_lflag & !libc::PENDIN
    );
    assert_eq!(after.c_iflag, tty.before.c_iflag);
    assert_eq!(after.c_oflag, tty.before.c_oflag);
    assert_eq!(after.c_cflag, tty.before.c_cflag);
    assert_eq!(after.c_cc, tty.before.c_cc);
    assert!(provider.finish().is_empty());
}

#[test]
fn next_opens_the_session_that_asks() {
    let provider = Peer::start(vec![response(&chat(Some(json!([call(
        0,
        "question",
        "printf asks"
    )]))))]);
    let root = fixture(&provider);
    let config_path = root.path().join("config.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&config_path).unwrap()).unwrap();
    config["profiles"]["fixture"]
        .as_object_mut()
        .unwrap()
        .remove("policy");
    write(&config_path, config);
    let (owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut connection = lh_daemon::client::open(&owner.state.join("daemon.sock"), true).unwrap();
    daemon::create(&mut connection, false);
    let asking = daemon::create(&mut connection, false);
    connection
        .send(&Up::Prompt {
            tag: 1,
            session: asking.clone(),
            key: 1,
            text: "go".into(),
            load: Vec::new(),
            files: Vec::new(),
        })
        .unwrap();
    let brief = daemon::brief(&mut connection, |brief| {
        brief.id == asking && brief.attention() == lh_session::roster::Attention::Asking
    });
    assert_eq!(brief.call.as_deref(), Some("printf asks"));

    // The list says what is asked, after the columns that line up. It is
    // called by its prompt, so the id it is reached by stands beside it.
    let mut list = crate::lh(root.path());
    list.arg("sessions").arg("--state-dir").arg(&owner.state);
    let listed = super::command::output(&mut list);
    lh_testkit::succeeded(&listed);
    let listed = String::from_utf8(listed.stdout).unwrap();
    let id = listed
        .lines()
        .find_map(|line| line.strip_prefix("go  asks you  "))
        .and_then(|rest| rest.strip_suffix(" · now  printf asks"));
    assert!(id.is_some_and(|id| id.len() >= 6 && asking.starts_with(id)), "{listed}");

    let mut tty = Pty::command(root.path(), &owner.state, "next", &[], &[]);
    assert_eq!(tty.session(&owner.state), asking);
    tty.shown(ANSWERS);
    tty.send(b"\x1b");
    tty.shown("approval deferred");
    tty.quit();
    assert_eq!(provider.finish().len(), 1);
}
