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
