use super::*;

#[test]
fn each_line_is_a_message_or_a_batch_of_them() {
    let lines = b"{\"a\":1}\n \n[{\"b\":2},{\"c\":3}]\n{\"d\":4}";
    let expected = [
        Ok(json!({"a": 1})),
        Ok(json!([{"b": 2}, {"c": 3}])),
        Ok(json!({"d": 4})),
    ];
    assert_eq!(incoming(lines.to_vec()), expected);
    // A line that is no message is skipped, and the next one still read.
    let not = Err("a line that is not a JSON-RPC message".to_owned());
    for line in [
        "not json",
        "\"text\"",
        "[]",
        "[{\"a\":1},2]",
        "[[{\"a\":1}]]",
    ] {
        let lines = format!("{{\"a\":0}}\n{line}\n{{\"b\":1}}\n");
        assert_eq!(
            incoming(lines.into_bytes()),
            [Ok(json!({"a": 0})), not.clone(), Ok(json!({"b": 1}))],
            "{line}"
        );
    }
    // Nine in a row are not a banner: the stream is broken, as no answer
    // can be told from a banner after that.
    let mut flood = incoming("not json\n".repeat(9).into_bytes());
    let broken = flood.pop().unwrap();
    assert_eq!(
        broken,
        Err("it sent a line that is not a JSON-RPC message, 9 in a row".to_owned())
    );
    assert_eq!(flood.len(), NOISE_LIMIT, "{flood:?}");
    // Noise between messages is not noise in a row: a banner before each
    // message leaves every message readable.
    let lines: String = (0..12)
        .map(|n| format!("{{\"n\":{n}}}\nnot json\n"))
        .collect();
    let read = incoming(lines.into_bytes());
    let messages = read.iter().filter(|line| line.is_ok()).count();
    assert_eq!(messages, 12, "{read:?}");
    assert!(
        !(read.iter()).any(|line| matches!(line, Err(why) if why.contains("in a row"))),
        "the streak was never broken: {read:?}"
    );
    // A message of 16 MiB passes; one byte more is kept short.
    let message = |size: usize| {
        let mut line = b"{\"p\":\"".to_vec();
        line.resize(size - 2, b'x');
        line.extend(b"\"}\n");
        line
    };
    assert!(matches!(
        incoming(message(OUTPUT_LIMIT)).as_slice(),
        [Ok(_)]
    ));
    let past = [Err("oversized".to_owned())];
    assert_eq!(incoming(message(OUTPUT_LIMIT + 1)), past);
    // A line that never ends cannot be skipped: the stream is broken.
    let unterminated = vec![b'x'; OUTPUT_LIMIT + 1];
    assert_eq!(
        incoming(unterminated),
        [Err(
            "it sent a message past 16 MiB that never ended".to_owned()
        )]
    );
}

#[test]
fn a_line_past_the_limit_that_does_not_end_in_the_drain_budget_breaks_the_stream() {
    // Exactly what a drain may read: one byte more would end, so a drain
    // without its budget says "never ended" instead of hanging.
    let budget = || (DRAIN_LIMIT * DRAIN_PAGES) as u64;
    // 16 MiB without a newline, then the rest of that budget: skipping it
    // gives up after 64 MiB, rather than reading a runaway stream.
    let line = vec![b'x'; OUTPUT_LIMIT + 1];
    let stream = Cursor::new(line).chain(std::io::repeat(b'y').take(budget()));
    let (sender, receiver) = mpsc::sync_channel(QUEUE);
    let reader = thread::spawn(move || read(stream, &sender));
    let said = (receiver.iter())
        .map(|incoming| match incoming {
            Incoming::Broken(why) => why,
            _ => "not broken".into(),
        })
        .next();
    let expected = format!(
        "it sent a message past {} MiB that did not end in {} MiB",
        OUTPUT_LIMIT / (1024 * 1024),
        DRAIN_LIMIT * DRAIN_PAGES / (1024 * 1024)
    );
    assert_eq!(said, Some(expected));
    joined(reader);
}

/// A failed read is not an end of output: the caller hears why it stopped.
#[test]
fn a_read_that_fails_breaks_the_stream_instead_of_ending_it() {
    /// One message, then reads that fail, as a pipe does when its writer dies.
    struct Failing(Option<&'static [u8]>);
    impl Read for Failing {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let Some(line) = self.0.take() else {
                return Err(io::Error::other("the pipe broke"));
            };
            bytes[..line.len()].copy_from_slice(line);
            Ok(line.len())
        }
    }

    let (sender, receiver) = mpsc::sync_channel(QUEUE);
    let source = Failing(Some(b"{\"a\":1}\n"));
    let reader = thread::spawn(move || read(source, &sender));

    // The message read before the failure still arrives, and then the failure
    // itself: told "it exited before it answered", a caller would take a broken
    // pipe for a server that stopped.
    let said = (receiver.iter()).map(|incoming| match incoming {
        Incoming::Messages { bytes } => String::from_utf8(bytes).unwrap(),
        Incoming::Noise(why) => why,
        Incoming::Oversized { .. } => "oversized".into(),
        Incoming::Broken(why) => why,
    });
    let said = said.collect::<Vec<_>>();

    assert_eq!(
        said,
        ["{\"a\":1}", "reading its output failed: the pipe broke"]
    );
    joined(reader);
}

#[test]
fn the_reader_holds_a_few_messages_and_stops_when_lh_does() {
    /// One notification per read, without end, counted.
    struct Endless(Arc<AtomicUsize>);
    impl Read for Endless {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let line = b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n";
            self.0.fetch_add(1, Ordering::SeqCst);
            bytes[..line.len()].copy_from_slice(line);
            Ok(line.len())
        }
    }
    let read_lines = Arc::new(AtomicUsize::new(0));
    let (sender, receiver) = mpsc::sync_channel(QUEUE);
    let source = Endless(Arc::clone(&read_lines));
    let reader = thread::spawn(move || read(source, &sender));
    // It fills the queue, holds one more line, and waits for lh.
    for taken in 0..4 {
        let most = taken + QUEUE + 1;
        assert!(
            until(|| read_lines.load(Ordering::SeqCst) >= most),
            "the reader stopped"
        );
        assert_eq!(read_lines.load(Ordering::SeqCst), most);
        assert!(matches!(receiver.recv(), Ok(Incoming::Messages { .. })));
    }
    drop(receiver);
    joined(reader);
}

/// Log-open failures are visible instead of silently draining stderr into nothing.
#[test]
fn an_unwritable_stderr_log_refuses_server_start() {
    let fake = fixture("2025-06-18");
    fs::create_dir(fake.dir.path().join("mcp-fake.log")).unwrap();
    let Err(Failure::Failed(why)) = fake.tools() else {
        panic!("log must fail");
    };
    assert!(
        why.contains("could not open its stderr log mcp-fake.log"),
        "{why}"
    );
}

/// A stuck or lost helper cannot make cleanup wait without bound or claim capture succeeded.
#[test]
fn stderr_completion_is_bounded_and_reports_lost_helpers() {
    let fake = fixture("2025-06-18");
    fake.tools().unwrap();
    let wire = fake.stdio("fake");
    let _removed = fake.servers.running.lock().unwrap().remove("fake");
    let mut server = wire.lock().unwrap();
    server.stop();
    let clock = Clock::test(None);
    let deadline = clock.now();

    let (sender, receiver) = mpsc::channel();
    server.stderr_done = Some(receiver);
    server.drain_stderr(&clock, deadline);
    assert_eq!(
        server.stderr_error.as_deref(),
        Some("did not drain before the cleanup deadline")
    );
    drop(sender);

    let (sender, receiver) = mpsc::channel();
    drop(sender);
    server.stderr_done = Some(receiver);
    server.drain_stderr(&clock, deadline);
    assert_eq!(
        server.stderr_error.as_deref(),
        Some("its capture helper stopped")
    );

    let (sender, receiver) = mpsc::channel();
    sender
        .send(Err(io::Error::other("cannot save stderr")))
        .unwrap();
    server.stderr_done = Some(receiver);
    server.drain_stderr(&clock, deadline);
    let Failure::Failed(why) = server.died("stopped") else {
        panic!("failure expected");
    };
    assert!(
        why.contains("stderr capture failed: cannot save stderr"),
        "{why}"
    );
}

/// A failed log write still drains the pipe but no longer pretends capture succeeded.
#[test]
fn stderr_write_failure_is_reported_after_draining() {
    let dir = tempdir();
    let path = dir.path().join("log");
    fs::write(&path, "before").unwrap();
    let mut input = Cursor::new(b"failure reason".to_vec());
    assert!(keep(&mut input, Some(File::open(&path).unwrap())).is_err());
    assert_eq!(input.position(), b"failure reason".len() as u64);
    assert_eq!(fs::read_to_string(path).unwrap(), "before");
}

#[test]
fn a_log_keeps_the_newest_stderr_under_its_limit() {
    let dir = tempdir();
    let path = dir.path().join("mcp-fake.log");
    fs::write(&path, "before\n").unwrap();
    let open = || File::options().read(true).write(true).open(&path).ok();
    let mut stderr = Cursor::new(vec![b'x'; LOG_LIMIT as usize - 7]);
    keep(&mut stderr, open()).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), LOG_LIMIT);
    assert_eq!(stderr.position(), LOG_LIMIT - 7);
    // A full log starts over: what came last is what it keeps.
    let mut stderr = Cursor::new(b"crash reason\n".to_vec());
    keep(&mut stderr, open()).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"crash reason\n");
    // Without a log, all is read too.
    let mut stderr = Cursor::new(b"more".to_vec());
    keep(&mut stderr, None).unwrap();
    assert_eq!(stderr.position(), 4);
}

#[test]
fn a_server_gets_only_its_environment_and_restarts_when_it_or_its_directory_changes() {
    let fake = fixture("2025-06-18");
    // The server's whole environment, started with `environment`.
    let started = |environment: &[(&str, &str)]| {
        let mut launch = fake.launch();
        launch.environment = environment
            .iter()
            .map(|(n, v)| (n.into(), v.into()))
            .collect();
        let text = fake.run("fake", &launch, "env");
        serde_json::from_str::<Map<String, Value>>(&text).unwrap()
    };
    let vars = started(&[("LH_TEST_ONE", "1")]);
    assert_eq!(vars["LH_TEST_ONE"], "1");
    assert!(!vars.contains_key("HOME"), "{vars:?}");
    // The same settings keep the server; other ones start it again.
    started(&[("LH_TEST_ONE", "1")]);
    let vars = started(&[("LH_TEST_TWO", "2")]);
    assert!(vars.contains_key("LH_TEST_TWO") && !vars.contains_key("LH_TEST_ONE"));
    assert_eq!(fake.count("initialize"), 2);
    // The same directory keeps the server; another starts it again.
    let (a, b) = (fake.dir.path().join("a"), fake.dir.path().join("b"));
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    for directory in [&a, &a, &b] {
        let launch = Launch {
            directory: Some(directory),
            ..fake.launch()
        };
        fake.run("fake", &launch, "echo");
    }
    assert_eq!(fake.count("initialize"), 4);
}

#[test]
fn a_closed_stdin_fails_before_the_deadline() {
    let fake = fixture("2025-06-18");
    let launch = fake.with(&[("LH_TEST_MCP_CLOSE_STDIN", "1")]);
    let Err(Failure::Failed(why)) = fake.call_in(&launch, "echo") else {
        panic!("a closed stdin must fail before the deadline")
    };
    assert!(why.contains("stopped reading its input"), "{why}");
}

#[test]
fn a_call_that_times_out_stops_the_server_and_a_cancelled_one_tells_it() {
    let fake = fixture("2025-06-18");
    // The server moves the clock an hour and never answers: a timeout
    // stops it, as a notice could only race the kill.
    assert_eq!(fake.call("slow"), Err(Failure::Timeout));
    {
        let wire = fake.stdio("fake");
        let running = BTreeMap::from([("fake", wire.lock().unwrap())]);
        let server = &running["fake"];
        assert!(!server.alive(), "the timed-out server still runs");
        assert!(server.child().is_none(), "it was not reaped");
        assert!(server.exit().is_some(), "its exit was not recorded");
    }
    // A call cancelled before it goes is not sent.
    // Read whole, as the server may be writing a line.
    let received = fake.dir.path().join("received");
    let calls = || {
        let text = fs::read_to_string(&received).unwrap();
        text.matches(r#""method":"tools/call""#).count()
    };
    assert_eq!(
        fake.call_with("slow", &Flag::new(true)).err(),
        Some(Failure::Cancelled)
    );
    assert_eq!(calls(), 1);
    // One cancelled while it waits, in time for the hour, is.
    let flag = Flag::new(false);
    let bound = (fake.clock.now() + Duration::from_secs(7200), &flag);
    thread::scope(|scope| {
        scope.spawn(|| {
            assert!(until(|| calls() >= 2), "no second call");
            flag.store(true, Ordering::Relaxed);
        });
        let arguments = Map::new();
        let call = (fake.servers).call_raw("fake", &fake.launch(), ("slow", &arguments), bound);
        assert_eq!(call.err(), Some(Failure::Cancelled));
    });
    let cancelled = || {
        (fake.received().into_iter())
            .filter(|m| m["method"] == "notifications/cancelled")
            .map(|m| {
                (
                    m["params"]["requestId"].clone(),
                    m["params"]["reason"].clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    // The cancelled call was the second request of a second server: the
    // first one was stopped, so only the cancel is announced.
    assert!(until(|| !cancelled().is_empty()), "no notice");
    assert_eq!(cancelled(), [(json!(2), json!("cancelled by the user"))]);
    // The server that was cancelled goes on; the one that timed out is
    // started again.
    assert_eq!(fake.call("echo").unwrap().0, ECHO);
}

#[test]
fn a_server_of_another_version_is_refused_and_one_that_does_not_start_says_why() {
    let fake = fixture("1999-01-01");
    let Err(Failure::Failed(why)) = fake.tools() else {
        panic!("refused")
    };
    let expected =
        "it speaks MCP \"1999-01-01\"; lh speaks 2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05";
    assert_eq!(why, expected);
    let launch = Launch {
        program: Path::new("/nonexistent/server"),
        ..fake.launch()
    };
    let tools = fake.tools_in(&launch, true, (fake.until(), &Flag::new(false)));
    let Err(Failure::Failed(why)) = tools else {
        panic!("no server")
    };
    assert!(
        why.starts_with("/nonexistent/server did not start: "),
        "{why}"
    );
}

#[test]
fn a_banner_is_skipped_and_a_stream_of_them_ends() {
    let noisy = fixture("2025-06-18");
    let launch = noisy.with(&[("LH_TEST_MCP_NOISE", "2")]);
    let tools = noisy.tools_in(&launch, true, (noisy.until(), &Flag::new(false)));
    assert!(tools.is_ok(), "{:?}", tools.err());
    // The same server serves a call after its banner too.
    assert_eq!(noisy.call_in(&launch, "echo"), Ok(("{}".into(), false)));
    let hopeless = fixture("2025-06-18");
    let launch = hopeless.with(&[("LH_TEST_MCP_NOISE", "9")]);
    let tools = hopeless.tools_in(&launch, true, (hopeless.until(), &Flag::new(false)));
    let Err(Failure::Failed(why)) = tools else {
        panic!("nine noise lines in a row must end the stream")
    };
    assert!(why.contains("not a JSON-RPC message"), "{why}");
    // Without the noise it starts again, fresh, on the next use.
    let clean = hopeless.launch();
    let catalog = hopeless
        .tools_in(&clean, true, (hopeless.until(), &Flag::new(false)))
        .unwrap();
    assert!(
        (catalog.tools.iter()).any(|tool| tool.name == "echo"),
        "a clean start must serve the list the noisy one never answered"
    );
}

#[test]
fn a_notice_during_a_paginated_list_is_not_lost() {
    let fake = fixture("2025-06-18");
    let launch = fake.with(&[
        ("LH_TEST_MCP_LIST", "2,4"),
        ("LH_TEST_MCP_LIST_CHANGED", "1"),
    ]);
    let catalog = fake
        .tools_in(&launch, true, (fake.until(), &Flag::new(false)))
        .unwrap();
    assert_eq!(catalog.tools.len(), 8);
    // The notice came while page one was read, so the catalog is not
    // kept: the next use lists again instead of serving what it missed.
    let read = fake.count("tools/list");
    fake.tools_in(&launch, false, (fake.until(), &Flag::new(false)))
        .unwrap();
    assert!(
        fake.count("tools/list") > read,
        "the stale catalog was kept"
    );
}

#[test]
fn a_changed_tool_list_is_listed_again() {
    let fake = fixture("2025-06-18");
    let launch = fake.with(&[("LH_TEST_MCP_LIST_CHANGED", "1")]);
    let first = fake
        .tools_in(&launch, true, (fake.until(), &Flag::new(false)))
        .unwrap();
    assert!(!first.tools.iter().any(|tool| tool.name == "added"));
    // The notice it sends before the answer makes the catalog stale as
    // it is read, so the next use lists again and the new tool appears.
    let catalog = fake
        .tools_in(&launch, false, (fake.until(), &Flag::new(false)))
        .unwrap();
    assert!(catalog.tools.iter().any(|tool| tool.name == "added"));
    // A tool it stopped naming is gone from the catalog too.
    let catalog = fake
        .tools_in(&launch, false, (fake.until(), &Flag::new(false)))
        .unwrap();
    assert!(!catalog.tools.iter().any(|tool| tool.name == "fail"));
}

#[test]
fn a_timeout_starts_the_server_again_for_the_next_call() {
    let fake = fixture("2025-06-18");
    let flag = Flag::new(false);
    assert_eq!(fake.call_with("slow", &flag).err(), Some(Failure::Timeout));
    assert_eq!(fake.count("initialize"), 1);
    {
        let wire = fake.stdio("fake");
        let running = BTreeMap::from([("fake", wire.lock().unwrap())]);
        assert!(!running["fake"].alive(), "the timed-out server still runs");
        assert!(running["fake"].child().is_none(), "it was not reaped");
    }
    assert_eq!(fake.call_with("slow", &flag).err(), Some(Failure::Timeout));
    assert_eq!(fake.count("initialize"), 2, "a timeout starts it again");
}

#[test]
fn a_call_that_times_out_kills_a_server_that_ignores_term_and_its_stdin_closing() {
    let fake = fixture("2025-06-18");
    assert_eq!(fake.call("echo").unwrap().0, ECHO);
    // It ignores TERM and parks with its stdin closed: only a kill ends
    // it, so the timeout itself, not the next use, must leave nothing
    // running.
    assert_eq!(fake.call("deaf"), Err(Failure::Timeout));
    let wire = fake.stdio("fake");
    let _removed = fake.servers.running.lock().unwrap().remove("fake");
    let server = wire.lock().unwrap();
    assert!(server.child().is_none(), "the timed-out server still runs");
    assert!(
        server.exit().is_some_and(|exit| exit.code().is_none()),
        "it was not killed: {:?}",
        server.exit()
    );
}

/// The shell that starts the fake server in
/// [`a_fake_server_ends_when_the_test_that_started_it_is_killed`], ended by the
/// test or, if the test panics first, by this `Drop`: a shell left alive keeps
/// the server it parked running, its parent still there.
struct Shell(Option<Child>);
impl Shell {
    /// Ends it as a killed run would, with no cleanup of its own, then reaps it.
    fn end(&mut self) {
        let mut child = self.0.take().unwrap();
        // SAFETY: this test's own unreaped child, so the PID is still its own.
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGKILL);
        }
        child.wait().unwrap();
    }
}
impl Drop for Shell {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A killed test run reaches no `Drop`, so nothing in the test can end the
/// fake server it started. A `stubborn` one answers and then ignores TERM and
/// its stdin closing: only its parent's death ends it, and the output it holds
/// open closes with it.
#[test]
fn a_fake_server_ends_when_the_test_that_started_it_is_killed() {
    let fake = fixture("2025-06-18");
    let call = json!({"jsonrpc": "2.0", "id": 0, "method": "tools/call",
        "params": {"name": "stubborn"}});
    let fed = fake.dir.path().join("call");
    fs::write(&fed, format!("{call}\n")).unwrap();
    let wired = fake.dir.path().join("parent");
    // A parent of this test's own, so the test can end it as a killed run
    // does: the shell starts the server on the call it is fed, names itself as
    // the parent the server has, and waits. Its standard input is a file, as a
    // shell gives its own background.
    let script = format!(
        r#"LH_TEST_PARENT_PID="$$" "$@" < "{}" & echo $! > "{}"; wait"#,
        fed.display(),
        wired.display()
    );
    let mut shell = Command::new("/bin/sh");
    shell
        .args(["-c", &script, "--"])
        .args(&fake.command)
        .stdout(ProcessStdio::piped());
    // Started as every other child of this process is: a start beside a run's
    // final output check would hold a copy of that run's pipe.
    let mut spawned = crate::executor::spawn(&mut shell).unwrap();
    // The server's output is what keeps this pipe open once its parent is
    // gone, so it closes only when the server ends.
    let mut output = spawned.stdout.take().unwrap();
    let mut parent = Shell(Some(spawned));
    let heard = Arc::new(Mutex::new(String::new()));
    let copy = heard.clone();
    let answered = thread::spawn(move || {
        let mut chunk = [0u8; 1024];
        while let Ok(read) = output.read(&mut chunk)
            && read > 0
        {
            let text = String::from_utf8_lossy(&chunk[..read]).into_owned();
            copy.lock().unwrap().push_str(&text);
        }
    });
    let pid_of = || -> Option<libc::pid_t> {
        // A line the shell finished writing: a number still being written is
        // no process ID to signal.
        fs::read_to_string(&wired)
            .ok()?
            .strip_suffix('\n')?
            .parse()
            .ok()
    };
    assert!(
        until(|| pid_of().is_some()),
        "the fake server never started"
    );
    // It answered, and its stdin is closed behind it: only the end of its
    // parent can end it now.
    assert!(
        until(|| heard.lock().unwrap().contains("stubborn")),
        "the fake server never answered"
    );
    let server = pid_of().unwrap();
    parent.end();
    let ended = until(|| answered.is_finished());
    if !ended {
        // SAFETY: the fake server this test started, named by a line its own
        // parent finished writing.
        unsafe {
            libc::kill(server, libc::SIGKILL);
        }
    }
    answered.join().unwrap();
    let heard = heard.lock().unwrap().clone();
    assert!(
        ended,
        "the fake server outlived the parent that started it: {heard:?}"
    );
}

#[test]
fn an_initialize_answer_past_the_limit_fails_the_start() {
    let fake = fixture("2025-06-18");
    // Past 16 MiB of padding in the initialize answer: the server is no use
    // started, so it is stopped, and named as a failed start rather than
    // as a kept output of one that still runs.
    let launch = fake.with(&[("LH_TEST_MCP_INIT_PAD", "17000000")]);
    let tools = fake.tools_in(&launch, true, (fake.until(), &Flag::new(false)));
    let expected = Failure::Failed(format!(
        "its answer to initialize was past the {} MiB lh keeps",
        OUTPUT_LIMIT / (1024 * 1024)
    ));
    assert_eq!(tools.err(), Some(expected));
    // A start that fails inserts nothing; the partial server it dropped
    // was stopped and reaped by its own `Drop`, as `failed_helper_start_`
    // `reaps_the_guarded_server` checks for the same path.
    assert!(fake.servers.running.lock().unwrap().is_empty());
}

#[test]
fn an_answer_past_the_limit_is_kept_short_and_the_server_survives() {
    let fake = fixture("2025-06-18");
    let launch = fake.with(&[("LH_TEST_MCP_OVERSIZED", "1")]);
    let flag = Flag::new(false);
    let empty = Map::new();
    let call = |tool: &str| {
        fake.servers
            .call_raw("fake", &launch, (tool, &empty), (fake.until(), &flag))
    };
    let Err(Failure::Oversized(bytes)) = call("huge") else {
        panic!("17 MiB is past the limit")
    };
    assert_eq!(bytes.len(), lh_core::conversation::OUTPUT_LIMIT);
    let echo: Value = serde_json::from_str(call("echo").unwrap().get()).unwrap();
    assert_eq!(echo["content"][0]["text"], "{}");
    assert_eq!(fake.count("initialize"), 1, "it answered, and stayed");
}

#[test]
fn an_oversized_answer_to_another_request_is_not_this_ones() {
    let fake = fixture("2025-06-18");
    let launch = fake.with(&[("LH_TEST_MCP_OVERSIZED", "1")]);
    // The server answers an older id with 17 MiB first: lh skips that
    // answer and reads the one it waits for.
    assert_eq!(fake.call_in(&launch, "stale"), Ok(("fresh".into(), false)));
}

#[test]
fn a_stale_oversized_answer_does_not_hold_a_call_past_its_deadline() {
    let fake = fixture("2025-06-18");
    let launch = fake.with(&[("LH_TEST_MCP_STALE_MS", "3600000")]);
    // The only answer names an older request, and the clock has moved an
    // hour: the call times out rather than take it.
    assert_eq!(fake.call_in(&launch, "stale"), Err(Failure::Timeout));
}
