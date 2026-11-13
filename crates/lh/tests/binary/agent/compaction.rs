#[test]
#[ignore = "gap: G02 compaction trigger/tail/failure semantics differ"]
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
        let extra = json!({"wire":wire,"compact":["snips/compact"],"compact_threshold":10000});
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
        expected.push(checkpoint("the summary"));
        let prior = sent(wire, &requests[1]);
        expected.extend_from_slice(&prior[1..prior.len() - 1]);
        assert_eq!(sent(wire, &requests[2]), expected, "{wire}");
        expected.push(said("assistant", "after the compaction"));
        expected.push(said("user", "second"));
        assert_eq!(sent(wire, &requests[3]), expected, "{wire}");
        let log = log(dir);
        let edit = of_type(&log, "edit")[0];
        assert_eq!(edit["kind"], "compaction");
        let kept = edit["messages"].as_array().unwrap();
        assert!(kept.len() >= 3);
        assert_eq!(kept[1]["content"], "the summary");
        assert!(kept[0]["end"].as_u64().is_some());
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

#[test]
#[ignore = "gap: G02 compaction trigger/tail/failure semantics differ"]
fn a_failed_compaction_changes_nothing_and_pauses_the_turn() {
    let wire = "chat_completions";
    let calls = json!([call(0, "call-1", "echo tool-output")]);
    let replies = vec![
        reported(wire, &stream(wire, Some(calls)), 10000),
        error_reply("400 Bad Request"),
        answer(wire, "after the failure"),
    ];
    let (tmp, peer) = fixture(replies, json!({"compact_threshold":10000}));
    let output = run(tmp.path(), "first");
    assert!(!output.status.success());
    assert_eq!(kinds(&output, "compacting"), 1);
    let compacted = stdout(&output);
    assert!(
        compacted.contains(&failed_compaction("HttpStatus")),
        "{compacted}"
    );
    let requests = peer.stop();
    assert_eq!(requests.len(), 2);
    // Without a `compact` snippet the built-in prompt is sent; the failure left the
    // conversation as it was.
    assert_eq!(last_sent(wire, &requests[1]), COMPACT);
    assert!(of_type(&log(tmp.path()), "edit").is_empty());
}

#[test]
#[ignore = "gap: G02 compaction trigger/tail/failure semantics differ"]
fn an_unusable_summary_preserves_history_and_pauses_automatic_work() {
    for wire in WIRES {
        let empty = stream(wire, None).replace("\"finished\"", "\" \"");
        // The empty summary is retried until no retry is left.
        let mut replies = vec![work(wire, "work")];
        replies.extend(vec![reported(wire, &empty, 10000); 1 + RETRIES]);
        replies.push(answer(wire, "continued"));
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
        let output = run(tmp.path(), "work");
        assert!(!output.status.success());
        let stdout = stdout(&output);
        assert!(
            stdout.contains(&failed_compaction("EmptyResponse")),
            "{wire}: {stdout}"
        );
        let requests = peer.stop();
        assert_eq!(requests.len(), 2 + RETRIES);
        assert!(of_type(&log(tmp.path()), "edit").is_empty());
    }
}

/// A real OS write error after the summary request must stop the turn,
/// keep the performed work/accounting, and end the compaction activity.
#[test]
#[ignore = "gap: G03 log-failure injection must target the owning daemon, not the run process"]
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
    let wire = "chat_completions";
    // Keep each SSE event below its independent bound; the assembled
    // summary is valid but too large for the child's regular-file limit.
    let chunk = "summary-that-cannot-be-logged ".repeat(1024);
    let mut summary: Vec<Value> = (0..16)
        .map(|_| json!({"choices":[{"index":0,"delta":{"content":chunk}}]}))
        .collect();
    summary.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    let calls = json!([call(0, "work", "sh -c 'printf x >> counter'")]);
    let replies = [
        reported(wire, &stream(wire, Some(calls)), 10000),
        reported(wire, &events(&summary), 10000),
        // Surplus replies expose an unintended automatic continuation.
        answer(wire, "recovered"),
        answer(wire, "unintended second continuation"),
    ];
    let count = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&count);
    let peer = Peer::serve(replies.len(), move |n, stream| {
        served.fetch_add(1, Ordering::SeqCst);
        stream.write_all(&replies[n]).unwrap();
    });
    let (tmp, _) = fixture(
        Vec::new(),
        json!({"endpoint":peer.url,"compact_threshold":10000}),
    );
    let dir = tmp.path();
    let mut command = turned(dir, "work");
    // SAFETY: only this child changes its limit/signal disposition. On the
    // supported Darwin/Linux libcs these wrappers make nonallocating syscalls;
    // no shared Rust state is accessed between fork and exec.
    // Ignored SIGXFSZ survives exec, so exceeding the limit returns EFBIG
    // instead of killing the child. Pipes/sockets are not regular files.
    unsafe {
        command.pre_exec(|| {
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            if libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if limit.rlim_max < CAP {
                return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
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
    let child = crate::forked(
        command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped()),
    );
    let output = lh_testkit::collect(child);
    assert_eq!(output.status.code(), Some(1), "{:?}", output);
    let served = count.load(Ordering::SeqCst);
    assert_eq!(served, 2, "no inference after the write fails");
    assert_eq!(read(dir, "counter"), b"x");
    let session = crate::command::path(dir, "session");
    let persisted = read(dir, "session/conversation.jsonl");
    assert!(persisted.len() < CAP as usize && persisted.ends_with(b"\n"));
    let log = log(dir);
    assert_eq!(log.last().unwrap()["type"], "attempt");
    assert_eq!(of_type(&log, "attempt").len(), 2);
    assert_eq!(log.last().unwrap()["usage"]["prompt_tokens"], 10000);
    assert!(log.iter().all(|r| r["type"] != "edit"));
    assert!(log.iter().any(|r| r["message"]["role"] == "tool"));
    assert!(
        !log.iter()
            .any(|r| r["type"] == "edit" || r["type"] == "done")
    );
    let history = || {
        let flag = ::lh_host::cancel::Flag::new(false);
        ::lh_host::session::history(&session, &flag).unwrap()
    };
    let failed = history();
    assert!(
        failed.open && !failed.torn,
        "failed work is not persisted as Done"
    );
    assert!(
        failed
            .messages
            .iter()
            .all(|message| message.prompt.is_none())
    );
    assert!(!String::from_utf8_lossy(&persisted).contains("summary-that-cannot-be-logged"));
    let events: Vec<Value> = (stdout(&output).lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let compacted = events.iter().find(|e| e["type"] == "compacted");
    let compacted = compacted.expect("a failed write must end compaction activity");
    assert_eq!(compacted["error"], "IoError");
    let detail = compacted["detail"].as_str().unwrap();
    assert!(
        detail.contains(&format!("os error {}", libc::EFBIG)),
        "{compacted}"
    );
    let done = events.iter().find(|e| e["type"] == "done").unwrap();
    assert_eq!(done["error"], "IoError");
    assert_eq!(done["detail"], compacted["detail"]);
    // Reopening is like an interrupted turn, not an automatic repair or
    // replay: the written compaction prompt remains, followed by NEW work.
    let mut config = config_of(dir);
    config["profiles"]["fixture"]
        .as_object_mut()
        .unwrap()
        .remove("compact_threshold");
    write(&dir.join("config"), config);
    lh_testkit::succeeded(&run(dir, "new work"));
    let requests = peer.stop();
    assert_eq!(requests.len(), 3);
    assert_eq!(last_sent(wire, &requests[1]), COMPACT);
    let resumed = sent(wire, &requests[2]);
    assert_eq!(resumed.last(), Some(&said("user", "new work")));
    assert!(!resumed.iter().any(|(_, text)| text == COMPACT));
    assert_eq!(read(dir, "counter"), b"x");
    let recovered = history();
    assert!(!recovered.open && !recovered.torn);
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
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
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

/// A rejected summary must not execute even an allowed call, including one
/// before an unanswerable approval whose rollback could hide its effects.
#[test]
#[ignore = "gap: G02 compaction trigger/tail/failure semantics differ"]
fn a_compaction_never_executes_a_summary_tool_call() {
    for (wire, asks) in WIRES
        .iter()
        .flat_map(|wire| [(*wire, false), (*wire, true)])
    {
        let effect = "sh -c 'printf side-effect > summary-marker'";
        let mut calls = vec![call(0, "summary-effect", effect)];
        if asks {
            calls.push(call(1, "summary-approval", "needs-approval"));
        }
        let replies = vec![
            work(wire, "work"),
            reported(wire, &stream(wire, Some(json!(calls))), 10000),
            answer(wire, "after rejection"),
            // A surplus reply lets unintended summary continuation finish,
            // so execution is diagnosed without waiting for a missing reply.
            answer(wire, "after old summary"),
        ];
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
        let output = run(tmp.path(), "work");
        assert!(!output.status.success());
        let stdout = stdout(&output);
        let ran = tmp.path().join("summary-marker").exists();
        assert!(!ran, "{wire}, asks={asks}: {stdout}");
        assert!(
            stdout.contains(&failed_compaction("SummaryToolCall")),
            "{stdout}"
        );
        let log = log(tmp.path());
        let attempts = of_type(&log, "attempt");
        assert_eq!(attempts.len(), 2);
        assert!(of_type(&log, "edit").is_empty());
        let logged = serde_json::to_string(&log).unwrap();
        assert!(!logged.contains("summary-effect"));
        assert!(!logged.contains("summary-approval"));
        // Request accounting survives even though its unusable reply does not.
        assert!(
            attempts
                .iter()
                .all(|r| r["usage"]["prompt_tokens"] == 10000)
        );
        let mut requests = peer.stop();
        assert_eq!(requests.len(), 2, "{wire}");
        let summary = requests.remove(1);
        assert_eq!(last_sent(wire, &summary), COMPACT);
        assert_eq!(requests.len(), 1);
    }
}

/// A compaction that failed on its own is not sent again after the next
/// batch of the same turn, though the context is still past the threshold.
#[test]
#[ignore = "gap: G02 compaction trigger/tail/failure semantics differ"]
fn a_failed_automatic_compaction_is_not_retried_in_the_same_turn() {
    let wire = "chat_completions";
    let replies = vec![
        work(wire, "work"),
        // The summary asks for a tool: the compaction fails on its own.
        work(wire, "summary"),
        work(wire, "more"),
        answer(wire, "done"),
        // A surplus reply lets a second compaction finish, so it is counted
        // rather than waited for.
        answer(wire, "surplus"),
    ];
    let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
    let output = run(tmp.path(), "work");
    assert!(!output.status.success());
    let stdout = stdout(&output);
    let compactions = stdout.matches(r#""type":"compacted""#).count();
    assert_eq!(compactions, 1, "{stdout}");
    let requests = peer.stop();
    let summaries = (requests.iter())
        .filter(|request| last_sent(wire, request) == COMPACT)
        .count();
    assert_eq!(summaries, 1);
    assert_eq!(requests.len(), 2);
}
fn run_at(dir: &Path, session: &str, prompt: &str, args: &[&str]) -> Output {
    crate::command::output(lh(dir).args(turn("config", session, prompt)).args(args))
}
/// A script resumes a session by id, as the UI's `Resume:` line does: as
/// created, in capitals (exact first, then folded), with a leading `~/` as the
/// home directory, which lh sets to the test's.
#[test]
#[ignore = "gap: G02 compaction trigger/tail/failure semantics differ"]
fn a_chat_only_turn_compacts_at_the_next_prompt_without_losing_it() {
    for wire in WIRES {
        // No tool call at all: each reply ends its turn, so nothing but the
        // threshold can start a compaction.
        let replies = vec![
            reported(wire, &stream(wire, None), 10000),
            answer(wire, "the summary"),
            answer(wire, "second answer"),
        ];
        let (tmp, peer) = fixture(replies, json!({"wire":wire,"compact_threshold":10000}));
        let first = run(tmp.path(), "first");
        lh_testkit::succeeded(&first);
        assert_eq!(
            kinds(&first, "compacting"),
            0,
            "nothing to compact yet: {wire}"
        );
        // The first turn left the context at the threshold. The next prompt
        // compacts before it is recorded, then asks it against the summary.
        let second = run(tmp.path(), "second");
        lh_testkit::succeeded(&second);
        assert_eq!(kinds(&second, "compacting"), 1, "{wire}");
        let output = stdout(&second);
        let answered = output.contains(r#""content":"second answer""#);
        assert!(answered, "the user is answered, not summarized: {output}");
        let requests = peer.finish();
        assert_eq!(requests.len(), 3, "{wire}");
        // The compaction request is the first turn's reply, results, and the
        // summary prompt; the user's second prompt follows the edit.
        let compaction = sent(wire, &requests[1]).pop().unwrap();
        assert_eq!(compaction, said("user", COMPACT), "{wire}");
        let mut expected = sent(wire, &requests[0])[..1].to_vec();
        expected.push(checkpoint("the summary"));
        let prior = sent(wire, &requests[1]);
        expected.extend_from_slice(&prior[1..prior.len() - 1]);
        expected.push(said("user", "second"));
        assert_eq!(sent(wire, &requests[2]), expected, "{wire}");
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
