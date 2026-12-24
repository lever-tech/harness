/// At the threshold the harness rewrites the context itself: no request asks
/// a model for a summary, and the next request is the turn going on.
#[test]
fn a_threshold_refresh_asks_no_model_and_the_turn_goes_on() {
    for wire in WIRES {
        let calls = json!([call(0, "call-1", "echo tool-output")]);
        let replies = vec![
            reported(wire, &stream(wire, Some(calls)), 10000),
            answer(wire, "after the refresh"),
            answer(wire, "second answer"),
        ];
        let extra = json!({"model":{"provider":{"wire":wire},"compact_threshold":10000}});
        let (tmp, peer) = fixture(replies, extra);
        let dir = tmp.path();
        let output =
            crate::command::output(lh(dir).args(&turn("config", "./session", "first")[..7]));
        lh_testkit::succeeded(&output);
        assert_eq!(stdout(&output), "after the refresh\n", "{wire}");
        lh_testkit::succeeded(&run(dir, "second"));
        let requests = peer.finish();
        assert_eq!(requests.len(), 3, "{wire}");
        // The request after the refresh: where the conversation is, then
        // the messages as they were, the user's as it was typed, once.
        let refreshed = sent(wire, &requests[1]);
        let typed = |(role, text): &&(String, String)| role == "user" && text == "first";
        assert_eq!(refreshed.iter().filter(typed).count(), 1, "{wire}: {refreshed:?}");
        let typed_at = refreshed.iter().position(|said| typed(&said)).unwrap();
        let (role, note) = &refreshed[typed_at - 1];
        assert_eq!(role, "user", "{wire}");
        assert!(note.contains("`/chat/1` is the turn in progress whole, with a line for each call, 1 so far;"), "{wire}: {note}");
        // Read from the body: `sent` has no results of the Responses wire.
        let whole = body(&requests[1]).to_string();
        assert!(whole.contains("tool-output"), "{wire}: {whole}");
        // The second turn extends what the refresh left.
        assert_prefix_stable(wire, &requests[1..]);
        let mut expected = refreshed.clone();
        expected.push(said("assistant", "after the refresh"));
        expected.push(said("user", "second"));
        assert_eq!(sent(wire, &requests[2]), expected, "{wire}");
        let log = log(dir);
        let edits = of_type(&log, "edit");
        assert_eq!(edits.len(), 1, "{wire}");
        assert_eq!(edits[0]["kind"], "compaction");
        // What the session works with is said anew, then where the
        // conversation is, and the message by its record.
        let kept = edits[0]["entries"].as_array().unwrap();
        let notes: Vec<bool> = kept.iter().map(|e| e["prompt"] == "note").collect();
        assert_eq!(notes, [true, true, false, false, false], "{wire}: {kept:?}");
        assert!(kept[2..].iter().all(Value::is_u64), "a kept message is named by its record: {kept:?}");
        // Claude's thinking holds for the context it was thought in: the
        // reply a refresh kept goes without it.
        let kept_without = u64::from(wire == "anthropic_messages");
        assert_eq!(unsent(dir), [0, kept_without, kept_without], "{wire}");
    }
}

/// The owner, not the CLI view, must encounter the real write failure.
#[test]
fn a_late_reply_log_failure_stops_without_repeating_effects() {
    use std::{
        io::Write,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    const CAP: libc::rlim_t = 128 * 1024;
    let chunk = "reply-that-cannot-be-logged ".repeat(1024);
    let mut huge: Vec<Value> = (0..16)
        .map(|_| json!({"choices":[{"index":0,"delta":{"content":chunk}}]}))
        .collect();
    huge.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    let calls = json!([call(0, "work", "sh -c 'printf x >> counter'")]);
    let replies = [
        reported(
            "chat_completions",
            &stream("chat_completions", Some(calls)),
            10000,
        ),
        reported("chat_completions", &events(&huge), 10000),
        answer("chat_completions", "recovered"),
        answer("chat_completions", "unintended continuation"),
    ];
    let count = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&count);
    let peer = Peer::serve(replies.len(), move |n, stream| {
        served.fetch_add(1, Ordering::SeqCst);
        stream.write_all(&replies[n]).unwrap();
    });
    let (tmp, _) = fixture(
        Vec::new(),
        json!({"model":{"provider":{"endpoint":peer.url}}}),
    );
    let dir = tmp.path();
    let state = dir.join("daemon");
    let mut daemon = lh(dir);
    daemon
        .args(["daemon", "--state-dir"])
        .arg(&state)
        .args(["--config", "config"]);
    // SAFETY: these nonallocating syscalls change only the forked owner.
    // Ignoring SIGXFSZ makes a too-large regular-file write return EFBIG.
    unsafe {
        daemon.pre_exec(|| {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            limit.rlim_cur = CAP;
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == -1
                || libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let (mut owner, connection) = crate::daemon::Owner::launch(dir, daemon);
    drop(connection);
    let output = crate::command::output(lh(dir).args(["run", "--state-dir"]).arg(&state).args([
        "--session",
        "new",
        "--prompt",
        "work",
        "--json",
    ]));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(
        count.load(Ordering::SeqCst),
        2,
        "no inference after the failed append"
    );
    assert_eq!(fs::read(dir.join("counter")).unwrap(), b"x");
    let session = fs::read_dir(state.join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let id = session.file_name().unwrap().to_str().unwrap();
    let directory = lh_host::file::Directory::open(&session).unwrap();
    let records = lh_daemon::log::read(&directory).unwrap();
    let records: Vec<Value> = records
        .iter()
        .map(|r| serde_json::to_value(r).unwrap())
        .collect();
    assert_eq!(of_type(&records, "attempt").len(), 2);
    assert_eq!(records.last().unwrap()["type"], "attempt");
    assert_eq!(records.last().unwrap()["usage"]["prompt_tokens"], 10000);
    assert!(records.iter().any(|r| r["message"]["role"] == "tool"));
    assert!(
        !records
            .iter()
            .any(|r| r["type"] == "edit" || r["type"] == "done")
    );
    assert!(stdout(&output).contains("IoError"), "{output:?}");
    owner.stop(libc::SIGTERM);

    // Restart explicitly: a daemon's faulted actor is fixed for its lifetime.
    // Repair the unacknowledged tail, then accept NEW work.
    let mut daemon = lh(dir);
    daemon
        .args(["daemon", "--state-dir"])
        .arg(&state)
        .args(["--config", "config"]);
    let (mut owner, connection) = crate::daemon::Owner::launch(dir, daemon);
    drop(connection);
    let resumed = crate::command::output(lh(dir).args(["run", "--state-dir"]).arg(&state).args([
        "--session",
        id,
        "--prompt",
        "new work",
        "--json",
    ]));
    lh_testkit::succeeded(&resumed);
    owner.stop(libc::SIGTERM);
    let requests = peer.stop();
    assert_eq!(requests.len(), 3);
    assert_eq!(last_sent("chat_completions", &requests[2]), "new work");
    assert_eq!(fs::read(dir.join("counter")).unwrap(), b"x");
}

/// The next prompt must survive a refresh verbatim and get its own answer.
#[test]
fn a_chat_only_turn_refreshes_at_the_next_prompt_without_losing_it() {
    for wire in WIRES {
        // No tool call at all: each reply ends its turn, so nothing but the
        // threshold can start a refresh.
        let replies = vec![
            reported(wire, &stream(wire, None), 10000),
            answer(wire, "second answer"),
        ];
        let (tmp, peer) = fixture(replies, json!({"model":{"provider":{"wire":wire},"compact_threshold":10000}}));
        let first = run(tmp.path(), "first");
        lh_testkit::succeeded(&first);
        let edits = |output: &Output| {
            let printed = crate::command::printed(output);
            printed.iter().filter(|r| r["type"] == "edit").count()
        };
        assert_eq!(edits(&first), 0, "nothing to refresh yet: {wire}");
        // The first turn left the context at the threshold. The next prompt
        // must remain in the context the refresh leaves.
        let second = run(tmp.path(), "second");
        lh_testkit::succeeded(&second);
        assert_eq!(edits(&second), 1, "{wire}");
        let output = stdout(&second);
        let answered = output.contains(r#""content":"second answer""#);
        assert!(answered, "the user is answered: {output}");
        let requests = peer.finish();
        assert_eq!(requests.len(), 2, "no request asks for a summary: {wire}");
        let continued = sent(wire, &requests[1]);
        assert_eq!(
            continued
                .iter()
                .filter(|(role, text)| role == "user" && text == "second")
                .count(),
            1,
            "the next prompt must survive verbatim exactly once: {wire}: {continued:?}"
        );
        // The note the refresh wrote says where the conversation is, the
        // turn before stays as it was, and the prompt is the last thing
        // said: nothing was done for it yet.
        let noted = |(role, text): &(String, String)| {
            role == "user" && text.starts_with("Context was refreshed: ") && text.contains("`/chat`")
        };
        assert!(continued.iter().any(noted), "{wire}: {continued:?}");
        let first = |(role, text): &&(String, String)| role == "user" && text == "first";
        assert_eq!(continued.iter().filter(first).count(), 1, "{wire}: {continued:?}");
        assert_eq!(continued.last(), Some(&said("user", "second")), "{wire}");
        let log = log(tmp.path());
        let has = |key: &str, value: &str| log.iter().any(|r| r["message"][key] == value);
        assert!(
            log.iter()
                .any(|r| r["type"] == "edit" && r["kind"] == "compaction"),
            "{wire}"
        );
        assert!(has("content", "second"), "{wire}");
        let resumed = has("prompt", "resume");
        assert!(
            !resumed,
            "the user's own prompt asks it, so no resume prompt is sent: {wire}"
        );
    }
}

fn attempt_event(output: &Output) -> Value {
    crate::command::printed(output)
        .into_iter()
        .find(|event| event["type"] == "attempt")
        .unwrap()
}
