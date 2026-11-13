/// Tracing never changes a wire request or a model-visible message.
#[test]
#[ignore = "gap: G10 Trace records and retry/child provenance are not emitted"]
fn tracing_is_local_and_leaves_every_wire_request_unchanged() {
    for wire in WIRES {
        let tmp = lh_testkit::tempdir();
        let dir = tmp.path();
        let peer = Peer::start((0..3).map(|_| response(&stream(wire, None))).collect());
        let mut frames = Vec::new();
        let mut messages = Vec::new();
        for (name, tracing) in [("omitted", None), ("off", Some(false)), ("on", Some(true))] {
            let mut config = json!({"endpoint":peer.url,"model":"fixture","wire":wire,
                "allow_http":true,"api_key_command":"printf synthetic-tracing-secret",
                "cost":{"input_usd_per_million":1.0,"output_usd_per_million":2.0,
                    "above":{"tokens":1000,"input_usd_per_million":3.0,"output_usd_per_million":4.0}}});
            if let Some(tracing) = tracing {
                config["tracing"] = tracing.into();
            }
            configure(dir, config);
            let output = run(dir, "synthetic-private-prompt");
            lh_testkit::succeeded(&output);
            let on = tracing == Some(true);
            let log = log(dir);
            let traces = of_type(&log, "trace");
            assert_eq!(traces.len(), usize::from(on), "{wire}");
            let done = of_type(&log, "done")[0];
            assert!(done["ended_unix_ms"].is_u64(), "{wire}");
            let printed = (stdout(&output).lines())
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .find(|record| record["type"] == "done");
            assert_eq!(printed.as_ref(), Some(done), "{wire}");
            if on {
                assert!(done["ended_unix_ms"].as_u64().is_some());
                assert_eq!(traces[0]["cost"]["above"]["tokens"], 1000);
                let metadata = serde_json::to_string(&traces).unwrap();
                for private in [
                    "synthetic-tracing-secret",
                    "synthetic-private-prompt",
                    &peer.url,
                    "fixture",
                    "api_key_command",
                ] {
                    assert!(!metadata.contains(private), "metadata leaked {private}");
                }
            }
            fs::rename(crate::command::path(dir, "session"), dir.join(name)).unwrap();
            frames.push(of_type(&log, "frame")[0].clone());
            messages.push(
                of_type(&log, "message")
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>(),
            );
        }
        let requests = peer.finish();
        for index in 1..3 {
            assert_eq!(requests[0].body, requests[index].body, "{wire}");
            assert_eq!(frames[0], frames[index], "{wire}");
            assert_eq!(messages[0], messages[index], "{wire}");
        }
    }
}

#[test]
#[ignore = "gap: G11 completion timing excludes the old preflight ledger span"]
fn completion_ledger_includes_preflight_and_always_records_the_wall_end() {
    use std::io::Write;
    for enabled in [false, true] {
        let tmp = lh_testkit::tempdir();
        let dir = tmp.path().to_owned();
        let peer = Peer::serve(1, move |_, socket| {
            lh_testkit::advance(&dir, Duration::from_millis(700));
            socket.write_all(&finished()).unwrap();
        });
        let dir = tmp.path();
        configure(
            dir,
            json!({"endpoint":peer.url,"model":"fixture","allow_http":true,"tracing":enabled,
                "api_key_command":"printf 5000 > \"$LH_CLOCK\"; printf synthetic-key"}),
        );
        lh_testkit::succeeded(&run(dir, "work"));
        peer.finish();
        let log = log(dir);
        let (started, done) = (of_type(&log, "started")[0], of_type(&log, "done")[0]);
        let start = lh_host::clock::TEST_START_MS;
        assert_eq!(started["at_ms"], start + 5000);
        assert_eq!(done["total_ms"], 5700, "duration still includes preflight");
        assert_eq!(done["ended_unix_ms"], start + 5700);
        assert_eq!(done["by_phase"]["queued"], 5000);
        assert_eq!(done["by_phase"]["requested"], 700);
        let buckets: u64 = done["by_phase"]
            .as_object()
            .unwrap()
            .values()
            .map(|value| value.as_u64().unwrap())
            .sum();
        assert_eq!(buckets, 5700);
    }
}

#[test]
#[ignore = "gap: G10 Trace records and retry/child provenance are not emitted"]
fn tracing_can_toggle_on_resume_and_records_only_rates_for_the_logged_model() {
    let tmp = lh_testkit::tempdir();
    let dir = tmp.path();
    let peer = Peer::start(vec![finished(); 4]);
    let mut previous = Vec::new();
    for (index, enabled) in [false, true, false, true].into_iter().enumerate() {
        let model = if index == 3 {
            "changed-model"
        } else {
            "fixture"
        };
        configure(
            dir,
            json!({"endpoint":peer.url,"model":model,"allow_http":true,"tracing":enabled,
            "cost":{"input_usd_per_million":index + 1,"output_usd_per_million":2}}),
        );
        lh_testkit::succeeded(&run(dir, "continue"));
        let bytes = read(dir, "session/conversation.jsonl");
        assert!(bytes.starts_with(&previous));
        previous = bytes;
    }
    peer.finish();
    let log = log(dir);
    let traces = of_type(&log, "trace");
    assert_eq!(traces.len(), 2);
    assert_eq!(traces[0]["cost"]["input_usd_per_million"], 2.0);
    let unpriced = traces[1]["cost"].is_null();
    assert!(
        unpriced,
        "do not assign the changed model's rates to the old frame"
    );
    assert!(traces[0]["origin"].is_null());
    let completion_times: Vec<_> = (of_type(&log, "done").iter())
        .map(|record| record["ended_unix_ms"].is_u64())
        .collect();
    assert_eq!(completion_times, [true; 4]);
}

#[test]
#[ignore = "gap: G10 Trace records and retry/child provenance are not emitted"]
fn tracing_groups_retries_and_marks_compaction_requests() {
    let retry = b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let calls = chat(Some(json!([call(0, "trace-check", "printf result")])));
    let replies = vec![
        retry.to_vec(),
        reported("chat_completions", &calls, 10000),
        answer("chat_completions", "summary"),
        answer("chat_completions", "finished"),
    ];
    let (tmp, peer) = fixture(replies, json!({"tracing":true,"compact_threshold":10000}));
    lh_testkit::succeeded(&run(tmp.path(), "work"));
    peer.finish();
    let log = log(tmp.path());
    // Logical request groups and purpose already have durable evidence;
    // tracing adds no redundant per-attempt or per-request records.
    let attempts: Vec<_> = (of_type(&log, "attempt").iter())
        .map(|r| r["attempt"].as_u64().unwrap())
        .collect();
    assert_eq!(attempts, [1, 2, 1, 1]);
    assert!(
        log.iter()
            .any(|r| r["type"] == "edit" && r["kind"] == "compaction")
    );
    assert_eq!(of_type(&log, "trace").len(), 1);
}

#[test]
#[ignore = "gap: G10 Trace records and retry/child provenance are not emitted"]
fn child_tracing_is_independent_and_correlates_the_dispatch() {
    for (parent_on, child_on) in [(false, false), (false, true), (true, false), (true, true)] {
        let tmp = lh_testkit::tempdir();
        let dir = tmp.path();
        let start = json!({"name":"w","profile":"worker","prompt":"look"});
        let calls = json!([
            agent(0, "dispatch-1", start),
            agent(1, "wait-1", json!({"wait":["w"]}))
        ]);
        let lead = Peer::start(vec![response(&chat(Some(calls))), finished()]);
        let worker = Peer::start(vec![finished()]);
        let tracing = (json!({"tracing":parent_on}), json!({"tracing":child_on}));
        team(dir, (&lead, &worker), tracing);
        lh_testkit::succeeded(&run(dir, "delegate"));
        let parent_requests = lead.stop();
        let child_requests = worker.stop();
        assert_eq!(parent_requests.len(), 2, "{}", logged(dir));
        assert_eq!(child_requests.len(), 1, "{}", logged(dir));
        for (path, enabled) in [("session", parent_on), ("session/agents/w", child_on)] {
            let log = records(&dir.join(path).join("conversation.jsonl"));
            let traces = of_type(&log, "trace");
            assert_eq!(!traces.is_empty(), enabled);
            let done = of_type(&log, "done")[0];
            assert!(done["ended_unix_ms"].is_u64(), "{path}");
            if !(enabled && path.ends_with("/w")) {
                continue;
            }
            // The dispatch names the end of its durable policy batch,
            // which the child record follows.
            let parent = read(dir, "session/conversation.jsonl");
            let (mut end, mut parent_bytes) = (0, 0);
            for line in parent.split_inclusive(|byte| *byte == b'\n') {
                end += line.len();
                let record: Value = serde_json::from_slice(line).unwrap();
                match record["type"].as_str() {
                    Some("policy") => parent_bytes = end,
                    Some("child") => break,
                    _ => {}
                }
            }
            assert_eq!(
                traces[0]["origin"],
                json!({"turn":1,"tool_call_id":"dispatch-1","parent_bytes":parent_bytes})
            );
        }
    }
}
