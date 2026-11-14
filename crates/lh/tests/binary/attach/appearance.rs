//! Terminal contracts against a real daemon, without the removed TUI startup API.
use super::*;

#[test]
fn reply_text_arrives_while_the_turn_runs_not_after_it() {
    let (release, waiting) = mpsc::channel();
    let first = lh_testkit::events(&[
        json!({"choices":[{"index":0,"delta":{"content":"first half of the answer"}}]}),
    ]);
    let rest = lh_testkit::events(&[
        json!({"choices":[{"index":0,"delta":{"content":" and the second half"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let provider = Peer::serve(1, move |_, stream| {
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{first}", first.len() + rest.len()).unwrap();
        stream.flush().unwrap();
        waiting.recv_timeout(HANG).unwrap();
        stream.write_all(rest.as_bytes()).unwrap();
    });
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut tty = Pty::attach(root.path(), &owner.state, None);
    let session = tty.session(&owner.state);
    tty.send(b"what is it\r");
    tty.shown("first half of the answer");
    assert!(!tty.screen.text().contains("and the second half"));
    assert_eq!(
        turns(&owner.state, &session),
        0,
        "the turn is still streaming"
    );
    release.send(()).unwrap();
    tty.shown("and the second half");
    tty.finished(&owner.state, &session, 1);
    tty.quit();
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 1);
}

#[test]
fn no_color_leaves_every_row_in_the_terminal_colors() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut tty = Pty::with_env(root.path(), &owner.state, None, &[("NO_COLOR", "1")]);
    tty.session(&owner.state);
    tty.send(b"a visible draft");
    tty.shown("a visible draft");
    let output = String::from_utf8_lossy(&tty.output);
    assert!(
        !output.contains("[38;") && !output.contains("[48;"),
        "{output:?}"
    );
    tty.quit();
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}

#[test]
fn synchronized_frames_batch_keys_and_keep_terminal_modes_balanced() {
    let provider = Peer::start(vec![response(&chat(None))]);
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut tty = Pty::attach(root.path(), &owner.state, None);
    let session = tty.session(&owner.state);

    // The session is known to be empty: nothing else is on its way.
    tty.shown("every command");

    let before = tty.output.len();
    tty.send(&[b'x'; 100]);
    tty.shown(&"x".repeat(80));
    let batch = String::from_utf8_lossy(&tty.output[before..]);
    let frames = crate::terminal_frames::synchronized_frames(&batch);
    assert!(
        (1..=2).contains(&frames.len()),
        "{} frames: {batch:?}",
        frames.len()
    );
    for frame in frames {
        crate::terminal_frames::frame_cell_writing_rows(frame);
    }
    tty.send(b"\r");
    tty.finished(&owner.state, &session, 1);
    tty.quit();
    owner.stop(libc::SIGTERM);
    let requests = provider.finish();
    let body = lh_testkit::body(&requests[0]);
    assert_eq!(
        body["messages"].as_array().unwrap().last().unwrap()["content"],
        "x".repeat(100)
    );
}

#[test]
fn paging_up_shows_older_rows_and_keeps_the_input_live() {
    let replies = (0..3)
        .map(|n| {
            let stream = chat(None).replace(
                "finished",
                &format!("reply {n}\\n\\none\\n\\ntwo\\n\\nthree"),
            );
            response(&stream)
        })
        .collect();
    let provider = Peer::start(replies);
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);
    let mut tty = Pty::attach(root.path(), &owner.state, None);
    let session = tty.session(&owner.state);
    for n in 0..3 {
        tty.send(format!("prompt {n}\r").as_bytes());
        tty.finished(&owner.state, &session, n + 1);
        tty.shown(&format!("reply {n}"));
    }
    assert!(!tty.screen.text().contains("reply 0"));
    tty.send(b"\x1b[5~\x1b[5~");
    tty.shown("reply 0");
    tty.send(b"typing");
    tty.shown("typing");
    assert!(
        tty.screen.text().contains("reply 0"),
        "typing preserves the history position"
    );
    tty.send(b"\x1b[6~\x1b[6~");
    tty.until("latest reply", |tty| {
        !tty.screen.text().contains("reply 0") && tty.screen.text().contains("reply 2")
    });
    tty.shown("typing");
    tty.quit();
    owner.stop(libc::SIGTERM);
    assert_eq!(provider.finish().len(), 3);
}

/// The editor gets the terminal as lh found it, and lh has it again after.
#[test]
fn the_draft_is_written_in_the_persons_editor_and_comes_back() {
    let provider = Peer::start(vec![]);
    let root = fixture(&provider);
    let (mut owner, connection) = Owner::start(root.path());
    drop(connection);

    // An editor that shows what it was given, and writes its own.
    let editor = root.path().join("editor.sh");
    let script =
        "#!/bin/sh\nprintf 'given: %s.' \"$(cat \"$1\")\"\nprintf 'from the editor\\n' > \"$1\"\n";
    fs::write(&editor, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    fs::set_permissions(&editor, mode).unwrap();
    let editor = editor.to_str().unwrap();

    let env = [("VISUAL", ""), ("EDITOR", editor)];
    let mut tty = Pty::with_env(root.path(), &owner.state, None, &env);
    tty.session(&owner.state);
    tty.send(b"a first try");
    tty.shown("a first try");

    tty.send(b"\x07");
    tty.shown("from the editor");
    assert!(!tty.screen.text().contains("a first try"));

    // The editor wrote on the screen lh had left, in a terminal set back.
    let output = String::from_utf8_lossy(&tty.output);
    assert!(output.contains("given: a first try."), "{output:?}");

    tty.quit();
    owner.stop(libc::SIGTERM);
    assert!(provider.finish().is_empty());
}
