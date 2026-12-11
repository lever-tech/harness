#[test]
fn a_threshold_compaction_extends_the_cached_request_and_keeps_only_the_summary() {
    for wire in WIRES {
        let calls = json!([call(0, "call-1", "echo tool-output")]);
        let replies = vec![
            reported(wire, &stream(wire, Some(calls)), 10000),
            answer(wire, "the summary"),
            answer(wire, "after the compaction"),
            answer(wire, "second answer"),
        ];
        // The config's own prompts replace the built-in ones.
        let extra = json!({"model":{"provider":{"wire":wire},"compact_threshold":10000},"compact":["snips/compact"]});
        let (tmp, peer) = fixture(replies, extra);
        let dir = tmp.path();
        fs::create_dir(dir.join("snips")).unwrap();
        fs::write(dir.join("snips/compact"), "Summarize.").unwrap();
        // Text mode: the summary is not the answer.
        let output =
            crate::command::output(lh(dir).args(&turn("config", "./session", "first")[..7]));
        lh_testkit::succeeded(&output);
        assert_eq!(stdout(&output), "after the compaction\n", "{wire}");
        lh_testkit::succeeded(&run(dir, "second"));
        let requests = peer.finish();
        assert_eq!(requests.len(), 4, "{wire}");
        // Each request repeats the one before it, until the edit deletes.
        assert_prefix_stable(wire, &requests[..2]);
        assert_prefix_stable(wire, &requests[2..]);
        // The compaction request is the one before, its results, and the prompt.
        assert_eq!(last_sent(wire, &requests[1]), "Summarize.", "{wire}");
        let last = sent(wire, &requests[1]).pop().unwrap();
        assert_eq!(last.0, "user", "{wire}");
        // The turn goes on after the resume prompt, and the second turn
        // carries none of what the edit deleted.
        let mut expected = sent(wire, &requests[0])[..1].to_vec();
        expected.push(checkpoint(wire, "the summary"));
        let prior = sent(wire, &requests[1]);
        expected.extend_from_slice(&prior[1..prior.len() - 1]);
        assert_eq!(sent(wire, &requests[2]), expected, "{wire}");
        expected.push(said("assistant", "after the compaction"));
        expected.push(said("user", "second"));
        assert_eq!(sent(wire, &requests[3]), expected, "{wire}");
        let log = log(dir);
        let edit = of_type(&log, "edit")[0];
        assert_eq!(edit["kind"], "compaction");
        let kept = edit["entries"].as_array().unwrap();
        assert!(kept.len() >= 4);
        assert_eq!(kept[0]["content"], "the summary");
        assert_eq!(kept[0]["prompt"], "checkpoint");
        // What the session works with is said anew, before what is kept.
        assert_eq!(kept[1]["prompt"], "note");
        assert!(kept[2].is_u64(), "a kept message is named by its record: {}", kept[2]);
        assert!(
            log.iter()
                .any(|r| r["type"] == "edit" && r["kind"] == "compaction")
        );
        // The summary's thinking came after history the compaction removed,
        // so it is no longer sent, and each request after says so.
        let claude = wire == "anthropic_messages";
        let expected = if claude { [0, 0, 1, 1] } else { [0; 4] };
        assert_eq!(unsent(dir), expected, "{wire}");
    }
}

/// The owner, not the CLI view, must encounter the real write failure.
#[test]
fn a_late_summary_log_failure_stops_without_repeating_effects() {
    use std::{
        io::Write,
        os::unix::process::CommandExt,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    const CAP: libc::rlim_t = 128 * 1024;
    let chunk = "summary-that-cannot-be-logged ".repeat(1024);
    let mut summary: Vec<Value> = (0..16)
        .map(|_| json!({"choices":[{"index":0,"delta":{"content":chunk}}]}))
        .collect();
    summary.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    let calls = json!([call(0, "work", "sh -c 'printf x >> counter'")]);
    let replies = [
        reported(
            "chat_completions",
            &stream("chat_completions", Some(calls)),
            10000,
        ),
        reported("chat_completions", &events(&summary), 10000),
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
        json!({"model":{"provider":{"endpoint":peer.url},"compact_threshold":10000}}),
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

    // Restart explicitly: a daemon's configuration and faulted actor are fixed
    // for its lifetime. Repair the unacknowledged tail, then accept NEW work.
    let mut config = config_of(dir);
    config["profiles"]["fixture"]["model"]
        .as_object_mut()
        .unwrap()
        .remove("compact_threshold");
    write(&dir.join("config"), config);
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

#[test]
fn a_summary_retry_preserves_the_request_frame_and_attempt_accounting() {
    for wire in WIRES {
        let replies = vec![
            work(wire, "work"),
            error_reply("503 Service Unavailable"),
            answer(wire, "summary after retry"),
            answer(wire, "continued"),
        ];
        let (tmp, peer) = fixture(replies, json!({"model":{"provider":{"wire":wire},"compact_threshold":10000}}));
        lh_testkit::succeeded(&run(tmp.path(), "work"));
        let requests = peer.finish();
        assert_eq!(requests.len(), 4);
        assert_eq!(requests[1].body, requests[2].body, "{wire}");
        assert_prefix_stable(wire, &requests[..2]);
        let log = log(tmp.path());
        let attempts = of_type(&log, "attempt");
        let numbers: Vec<_> = attempts
            .iter()
            .map(|r| r["attempt"].as_u64().unwrap())
            .collect();
        assert_eq!(numbers, [1, 1, 2, 1]);
        assert_eq!(attempts[1]["error"], "HttpStatus");
        assert!((500..1000).contains(&attempts[1]["retry_ms"].as_u64().unwrap()));
        assert_eq!(attempts.iter().filter(|r| !r["usage"].is_null()).count(), 3);
    }
}

/// The next prompt must survive compaction verbatim and get its own answer.
#[test]
fn a_chat_only_turn_compacts_at_the_next_prompt_without_losing_it() {
    for wire in WIRES {
        // No tool call at all: each reply ends its turn, so nothing but the
        // threshold can start a compaction.
        let replies = vec![
            reported(wire, &stream(wire, None), 10000),
            answer(wire, "the summary"),
            answer(wire, "second answer"),
        ];
        let (tmp, peer) = fixture(replies, json!({"model":{"provider":{"wire":wire},"compact_threshold":10000}}));
        let first = run(tmp.path(), "first");
        lh_testkit::succeeded(&first);
        assert_eq!(
            crate::command::printed(&first)
                .iter()
                .filter(|r| r["type"] == "edit")
                .count(),
            0,
            "nothing to compact yet: {wire}"
        );
        // The first turn left the context at the threshold. The next prompt
        // must remain in the projected context after the summary edit.
        let second = run(tmp.path(), "second");
        lh_testkit::succeeded(&second);
        assert_eq!(
            crate::command::printed(&second)
                .iter()
                .filter(|r| r["type"] == "edit")
                .count(),
            1,
            "{wire}"
        );
        let output = stdout(&second);
        let answered = output.contains(r#""content":"second answer""#);
        assert!(answered, "the user is answered, not summarized: {output}");
        let requests = peer.finish();
        assert_eq!(requests.len(), 3, "{wire}");
        // The compaction request is the first turn's reply, results, and the
        // summary prompt; the user's second prompt follows the edit.
        let compaction = sent(wire, &requests[1]).pop().unwrap();
        assert_eq!(compaction, said("user", COMPACT), "{wire}");
        let continued = sent(wire, &requests[2]);
        assert_eq!(
            continued
                .iter()
                .filter(|(role, text)| role == "user" && text == "second")
                .count(),
            1,
            "the next prompt must survive verbatim exactly once: {wire}: {continued:?}"
        );
        // The summary the edit kept is sent whole, under the role its wire
        // gives a checkpoint.
        let kept = checkpoint(wire, "the summary");

        assert!(continued.contains(&kept), "{wire}: {continued:?}");
        let log = log(tmp.path());
        let has = |key: &str, value: &str| log.iter().any(|r| r["message"][key] == value);
        assert!(
            log.iter()
                .any(|r| r["type"] == "edit" && r["kind"] == "compaction"),
            "{wire}"
        );
        // The user's prompt survives the edit that dropped the first request.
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
