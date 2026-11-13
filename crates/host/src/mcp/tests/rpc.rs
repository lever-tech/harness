use super::*;

#[test]
fn failed_helper_start_reaps_the_guarded_server() {
    for role in ["stderr", "reader", "writer"] {
        let fake = fixture("2025-06-18");
        HELPER_FAILURE.with(|failure| failure.set(Some((role, None))));
        let Err(Failure::Failed(why)) = fake.tools() else {
            panic!("the helper must fail normally")
        };
        assert!(
            why.contains(&format!("could not start its {role} helper")),
            "{why}"
        );
        let pid = HELPER_FAILURE.with(|failure| failure.take().unwrap().1.unwrap());
        let mut status = 0;
        // SAFETY: a nonblocking wait for this test's already-cleaned child.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        let error = std::io::Error::last_os_error();
        assert_eq!(waited, -1);
        assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
        assert!(fake.servers.running.lock().unwrap().is_empty());
    }
}

#[test]
fn failed_initialization_kills_and_reaps_a_leader_that_joined_our_group() {
    use crate::executor::escaped_leader::Fixture;
    for cancelled in [false, true] {
        let fixture = Fixture::new();
        let command = fixture.command();
        let clock = fixture.clock.clone();
        let flag = Arc::new(Flag::new(false));
        let worker_flag = flag.clone();
        let worker = thread::spawn(move || {
            let args: Vec<_> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect();
            let environment = command.get_envs();
            let launch = Launch {
                program: Path::new(command.get_program()),
                args: &args,
                environment: environment
                    .map(|(n, v)| (n.to_owned(), v.unwrap().to_owned()))
                    .collect(),
                directory: command.get_current_dir(),
                logs: None,
            };
            let until = (clock.now() + Duration::from_secs(60), &*worker_flag);
            Server::start("escaped", &launch, until, &clock).err()
        });
        // `finish` asserts ECHILD: the production cleanup left no live
        // child behind, whether it cancelled or timed out.
        let failure = fixture.finish(worker, || match cancelled {
            true => flag.store(true, Ordering::Release),
            false => fixture.clock.advance(Duration::from_secs(60)),
        });
        let expected = if cancelled {
            Failure::Cancelled
        } else {
            Failure::Timeout
        };
        assert_eq!(failure, Some(expected));
    }
}

#[test]
fn cached_catalogs_share_metadata_keep_fences_and_fresh_lists_replace_only_the_cache() {
    let fake = fixture("2025-06-18");
    let first = fake.tools().unwrap();
    let methods = fake.methods();
    let flag = Flag::new(false);
    let cached = fake
        .tools_in(&fake.launch(), false, (fake.until(), &flag))
        .unwrap();
    assert!(Arc::ptr_eq(&first, &cached));
    assert!(std::ptr::eq(
        &first.tools[2].input_schema,
        &cached.tools[2].input_schema
    ));
    assert_eq!(fake.methods(), methods, "cache reads must not list again");
    // A cached catalog does not bypass cancellation or deadlines.
    let cancelled = fake.tools_in(&fake.launch(), false, (fake.until(), &Flag::new(true)));
    assert_eq!(cancelled.err(), Some(Failure::Cancelled));
    let late = fake.tools_in(&fake.launch(), false, (fake.clock.now(), &flag));
    assert_eq!(late.err(), Some(Failure::Timeout));
    let fresh = fake.tools().unwrap();
    assert!(!Arc::ptr_eq(&first, &fresh));
    assert_eq!(first.tools[2].input_schema, fresh.tools[2].input_schema);
    assert_eq!(first.tools[2].output_schema, fresh.tools[2].output_schema);
    assert_eq!((fake.count("initialize"), fake.count("tools/list")), (1, 4));
}

#[test]
fn a_tool_list_reply_at_its_deadline_is_not_success() {
    let fake = fixture("2025-06-18");
    let launch = fake.with(&[
        ("LH_TEST_MCP_LIST", "1,1"),
        ("LH_TEST_MCP_LIST_MS", "60000"),
    ]);
    let flag = Flag::new(false);
    let mut server = Server::start("fake", &launch, (fake.until(), &flag), &fake.clock).unwrap();
    // Exercise request admission itself, not the outer catalog fence.
    assert_eq!(
        server.list((fake.until(), &flag)).err(),
        Some(Failure::Timeout)
    );
}

#[test]
fn a_server_lists_describes_and_calls_its_tools() {
    let fake = fixture("2025-06-18");
    let tools = fake.tools().unwrap();
    let tools = &tools.tools;
    let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
    // Both pages, without the name lh cannot pass on.
    let all = [
        "echo",
        "fail",
        "structured",
        "parts",
        "crash",
        "slow",
        "ping",
        "env",
    ];
    assert_eq!(names, all);
    let listed = listing(tools.iter(), 0);
    assert!(listed.starts_with("echo: Gives its arguments back.\nfail: Fails.\nstructured\n"));
    assert_eq!(listing(&[], 0), "the server lists no tools\n");
    let described = describe(&tools[2]);
    assert!(
        described.starts_with("structured\n\ninput: {}"),
        "{described}"
    );
    assert!(described.contains("\noutput: object"), "{described}");
    assert!(!describe(&tools[0]).contains("\noutput:"));
    // Calls: text, an error, structured content, and other parts named.
    assert_eq!(fake.call("echo").unwrap(), (ECHO.into(), false));
    assert_eq!(fake.call("fail").unwrap(), ("it failed".into(), true));
    assert_eq!(fake.call("structured").unwrap().0, "{\n  \"n\": 1\n}");
    let parts =
        "see\n[image, not shown: image/png, 3 bytes]\n[resource_link, not shown: file:///x]";
    assert_eq!(fake.call("parts").unwrap().0, parts);
    let received = fake.received();
    let initialize = &received[0]["params"];
    assert_eq!(initialize["protocolVersion"], VERSIONS[0]);
    assert_eq!(initialize["clientInfo"]["name"], NAME);
    assert_eq!(received[1]["method"], "notifications/initialized");
    assert_eq!(received[3]["params"]["cursor"], "2");
    // One server served them all.
    assert_eq!(fake.count("initialize"), 1);
}

#[test]
fn lh_answers_ping_and_refuses_other_requests() {
    let fake = fixture("2024-11-05");
    let (text, error) = fake.call("ping").unwrap();
    assert!(!error);
    let answers: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        answers[0],
        json!({"jsonrpc": "2.0", "id": "s1", "result": {}})
    );
    assert_eq!(answers[1]["id"], "s2");
    assert_eq!(answers[1]["error"]["code"], -32601);
}

#[test]
fn a_server_that_exits_is_reaped_once_never_signalled_and_starts_again_on_next_use() {
    let fake = fixture("2025-03-26");
    let Err(Failure::Failed(why)) = fake.call("crash") else {
        panic!("the crash is a failure")
    };
    let expected = "it exited before it answered (exit 3); its stderr is in mcp-fake.log in the session directory";
    assert_eq!(why, expected);
    // Failure is not published until stderr has drained within the cleanup bound.
    let log = fake.dir.path().join("mcp-fake.log");
    let logged = || {
        fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("crashing on purpose")
    };
    assert!(logged(), "stderr must already be in the log");
    // Reaped, it has no process left to signal, so dropping it, as
    // starting it again would, only says how it exited.
    let wire = fake.stdio("fake");
    let _removed = fake.servers.running.lock().unwrap().remove("fake");
    let mut server = wire.lock().unwrap();
    assert!(server.child().is_none());
    assert_eq!(server.stop().and_then(|exit| exit.code()), Some(3));
    assert_eq!(server.stop().and_then(|exit| exit.code()), Some(3));
    assert_eq!(fake.call("echo").unwrap().0, ECHO);
    assert_eq!(fake.count("initialize"), 2);
}

#[test]
fn a_server_that_floods_lh_waits_for_it_and_lh_goes_on() {
    let fake = fixture("2025-06-18");
    assert_eq!(fake.call("flood").unwrap().0, "flooded");
    assert_eq!(fake.call("echo").unwrap().0, ECHO);
    // lh answered every ping, but the server read none while it sent
    // them: the answers past what its stdin and the queue hold were
    // dropped, not kept.
    let answers = (fake.received().iter())
        .filter(|m| m["id"].as_str().is_some_and(|id| id.starts_with('f')))
        .count();
    assert!(answers > QUEUE && answers < 10_000, "{answers}");
}

#[test]
fn a_server_that_exits_between_uses_starts_again_whatever_it_sent() {
    let fake = fixture("2025-06-18");
    assert_eq!(fake.call("burst").unwrap().0, "burst");
    // It exits with more waiting than lh takes between uses.
    let wire = fake.stdio("fake");
    let running = BTreeMap::from([("fake", wire.lock().unwrap())]);
    let pid = running["fake"].child().unwrap().id() as libc::pid_t;
    drop(running);
    assert!(until(|| executor::exited(pid).unwrap()), "it did not exit");
    assert_eq!(fake.call("echo").unwrap().0, ECHO);
    assert_eq!(fake.count("initialize"), 2);
}

#[test]
fn lh_answers_a_batchs_requests_in_one_batch() {
    let fake = fixture("2025-06-18");
    // A batch of notifications gets no answer, so the first line the
    // server reads answers its batch of requests.
    let answers: Value = serde_json::from_str(&fake.call("batch").unwrap().0).unwrap();
    let unknown = json!({"code": -32601, "message": "Method not found"});
    let expected = json!([
        {"jsonrpc": "2.0", "id": "b1", "result": {}},
        {"jsonrpc": "2.0", "id": "b2", "error": unknown}
    ]);
    assert_eq!(answers, expected);
    // The batch that held the reply had a ping too: lh answered it.
    assert_eq!(fake.call("echo").unwrap().0, ECHO);
    let pong = json!([{"jsonrpc": "2.0", "id": "b3", "result": {}}]);
    assert!(fake.received().contains(&pong));
}

#[test]
fn servers_that_ignore_term_stop_together_in_one_grace_period() {
    let fake = fixture("2025-06-18");
    for name in ["a", "b", "c", "d"] {
        assert_eq!(fake.run(name, &fake.launch(), "stubborn"), "stubborn");
    }
    // They keep their output open, so they wait out one grace period,
    // which the test clock passes at once.
    let started = fake.clock.now();
    drop(fake.servers);
    assert_eq!(fake.clock.since(started), GRACE);
}

#[test]
fn retired_sets_batch_stop_once_without_advancing_the_model_clock() {
    let fake = fixture("2025-06-18");
    let sets = [
        Arc::new(Servers::new(fake.clock.clone())),
        Arc::new(Servers::new(fake.clock.clone())),
    ];
    let (flag, arguments) = (Flag::new(false), Map::new());
    for servers in &sets {
        for name in ["a", "b"] {
            let until = (fake.until(), &flag);
            let result = servers.call(name, &fake.launch(), ("stubborn", &arguments), until);
            assert_eq!(content(&result.unwrap()).0, "stubborn");
        }
    }
    let model_start = fake.clock.now();
    let lifecycle = Clock::test(None);
    let cleanup_start = lifecycle.now();
    Servers::stop_batch(&sets, &lifecycle);
    assert_eq!(lifecycle.since(cleanup_start), GRACE);
    assert_eq!(fake.clock.since(model_start), Duration::ZERO);
    assert!(
        sets.iter()
            .all(|servers| servers.running.lock().unwrap().is_empty())
    );
    Servers::stop_batch(&sets, &lifecycle);
    assert_eq!(
        lifecycle.since(cleanup_start),
        GRACE,
        "retired maps must not stop twice"
    );
}

#[test]
fn a_tool_list_is_bounded_in_tools_and_pages() {
    let fake = fixture("2025-06-18");
    let failed = |why: &str| Err(Failure::Failed(why.into()));
    assert_eq!(fake.listed("64,16"), Ok(TOOL_LIMIT));
    assert_eq!(
        fake.listed("1,1025"),
        failed("it lists more than 1024 tools")
    );
    assert_eq!(fake.listed("65,1"), failed("its tool list passed 64 pages"));
    // The count is of the tools it listed, not of the ones lh kept: two
    // pages of 513 tools of 16 KiB (8.05 MiB each) keep fewer than 1024
    // in 4 MiB, and still count past the limit.
    let launch = fake.with(&[("LH_TEST_MCP_LIST", "2,513"), ("LH_TEST_MCP_FAT", "1")]);
    let listed = fake.tools_in(&launch, true, (fake.until(), &Flag::new(false)));
    assert_eq!(
        listed.err(),
        Some(Failure::Failed("it lists more than 1024 tools".into()))
    );
}

/// What the reader passes on from `bytes`: each message or batch, or
/// why it broke.

#[test]
fn bounded_rendering_preserves_small_content_and_pretty_json() {
    let result = json!({
        "content": [
            {"type": "image", "mimeType": "image/png", "data": "YWJj"},
            {"type": "text", "text": "first"},
            {"type": "resource", "resource": {"uri": "test:resource", "text": "xy"}},
            {"type": "text", "text": "second"}
        ],
        "structuredContent": {"ignored": true},
        "isError": true
    });
    let text = "first\nsecond\n[image, not shown: image/png, 3 bytes]\n[resource, not shown: test:resource, 2 bytes]";
    assert_eq!(content(&result), (text.into(), true));
    let pretty = "{\n  \"n\": [\n    1,\n    2\n  ]\n}";
    assert_eq!(
        content(&json!({"structuredContent": {"n": [1, 2]}})),
        (pretty.into(), false)
    );
    let empty =
        json!({"content": [{"type": "text", "text": ""}], "structuredContent": {"ignored": true}});
    assert_eq!(content(&empty), (String::new(), false));
    assert_eq!(content(&json!({})), (String::new(), false));
    let tool = Tool {
        name: "example".into(),
        description: "One line.\nNext line. \n".into(),
        input_schema: json!({"type": "object"}),
        output_schema: Some(json!({"type": "string"})),
        schema_dropped: false,
    };
    let described = "example\nOne line.\nNext line.\n\ninput: {}\n\noutput: string\n";
    assert_eq!(describe(&tool), described);
}

/// What capturing `text` as a command's output saves into `saved`.
fn captured(saved: &mut impl Write, text: &str) -> crate::executor::Run {
    use lh_core::conversation::Status;
    crate::executor::capture(saved, (Status::Exited, None, None), text.as_bytes(), 1024).unwrap()
}

#[test]
fn rendering_retains_exact_limits_and_utf8_overflow_evidence() {
    use lh_core::conversation::Status;
    // Literal boundary oracle, independent of the implementation's +4.
    let limit = 16 * 1024 * 1024;
    assert_eq!(OUTPUT_LIMIT, limit);
    for size in [limit - 1, limit, limit + 1] {
        let result = json!({"content": [{"type": "text", "text": "x".repeat(size)}]});
        let (text, error) = content(&result);
        assert!(!error);
        assert_eq!(text.len(), size);
        let run = captured(&mut io::sink(), &text);
        assert_eq!(run.total, size.min(limit));
        let status = if size > limit {
            Status::Limit
        } else {
            Status::Exited
        };
        assert_eq!(run.status, status);
        assert_eq!(run.error, (size > limit).then_some("OutputLimit"));
    }
    for seam in 0..4 {
        let original = format!("{}😀🦀", "x".repeat(limit - seam));
        let result = json!({"content": [{"type": "text", "text": original}]});
        let original = result["content"][0]["text"].as_str().unwrap();
        let (text, _) = content(&result);
        assert!(text.len() > limit && text.len() <= limit + 4);
        assert!(text.capacity() <= 2 * (limit + 4));
        assert!(
            original.starts_with(text.as_str()),
            "never synthesize a replacement character"
        );
        let mut saved = Vec::new();
        let run = captured(&mut saved, &text);
        assert_eq!(
            (run.status, run.error),
            (Status::Limit, Some("OutputLimit"))
        );
        assert_eq!(saved.as_slice(), &original.as_bytes()[..limit]);
    }
}

#[test]
fn an_accepted_compact_reply_cannot_expand_past_the_rendering_allowance() {
    use lh_core::conversation::Status;
    // 100 array levels are below JSON's normal recursion limit. This
    // real wire reply is <200 KiB, but its 90,000 deeply indented zeros
    // would need >17 MiB when pretty-printed without a bounded writer.
    let mut wire = String::from("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"structuredContent\":");
    wire.push_str(&"[".repeat(100));
    wire.push_str(&"0,".repeat(89_999));
    wire.push('0');
    wire.push_str(&"]".repeat(100));
    wire.push_str("}}\n");
    assert!(wire.len() < 200 * 1024);
    let mut messages = incoming(wire.into_bytes());
    assert_eq!(messages.len(), 1);
    let Value::Object(message) = messages.pop().unwrap().unwrap() else {
        panic!("the accepted reply must be an object")
    };
    let mut result = reply(message).unwrap();
    let (text, error) = content(&result);
    assert!(!error);
    assert!(text.starts_with("[\n  [\n    [\n"));
    assert!(text.len() > 16 * 1024 * 1024);
    assert!(text.len() <= 16 * 1024 * 1024 + 4);
    assert!(text.capacity() <= 2 * (16 * 1024 * 1024 + 4));
    let run = captured(&mut io::sink(), &text);
    assert_eq!(
        (run.status, run.error),
        (Status::Limit, Some("OutputLimit"))
    );
    assert_eq!(run.total, 16 * 1024 * 1024);
    // A schema one line cannot show is written out minified, never
    // prettified: this one would pass 17 MiB if `describe` expanded it.
    let tool = Tool {
        name: "deep".into(),
        description: String::new(),
        input_schema: result["structuredContent"].take(),
        output_schema: None,
        schema_dropped: false,
    };
    let described = describe(&tool);
    assert!(
        described.starts_with("deep\n\ninput: [[["),
        "{described:.64}"
    );
    assert!(described.len() < 1024 * 1024, "{} bytes", described.len());
}
