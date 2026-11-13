#[test]
#[ignore = "gap: G05 live external log/header edits are not reloaded or repaired as old authority did"]
fn interrupted_calls_are_closed_and_the_session_continues() {
    let counter = |c: char| format!("sh -c 'printf {c} >> counter'");
    let batch = json!([call(0, "one", &counter('x')), call(1, "two", &counter('y'))]);
    let third = json!([call(0, "third", &counter('z'))]);
    let replies = [Some(batch), None, Some(third), None].map(|calls| response(&chat(calls)));
    let (tmp, peer) = fixture(replies.into(), json!({}));
    let dir = tmp.path();
    assert!(run_in(dir).status.success());
    // Keep only the batch policy fence: both calls ran but all results were lost.
    let path = log_path(dir);
    let mut values = log(dir);
    let first = values.iter().position(|r| r["message"]["role"] == "tool");
    values.truncate(first.unwrap());
    write_records(&path, &values);
    // And as if it died while writing the next record.
    let mut damaged = fs::read(&path).unwrap();
    damaged.extend(b"{\"type\":\"pol");
    fs::write(&path, &damaged).unwrap();
    // The next run drops the cut line, keeping the log as it was.
    let output = run_in(dir);
    lh_testkit::succeeded(&output);
    let shown = stdout(&output);
    assert!(
        shown.contains("the log ended in a line cut short"),
        "{shown}"
    );
    assert_eq!(read(dir, "session/damaged-1.jsonl"), damaged);
    let kept = fs::read(&path).unwrap();
    assert!(kept.starts_with(&damaged[..damaged.len() - 11]));
    assert!(!String::from_utf8_lossy(&kept).contains("{\"type\":\"pol\n"));
    let body = body(&peer.finish()[2]);
    let messages = body["messages"].as_array().unwrap();
    let interrupted =
        "interrupted: the harness stopped while this call was pending; it may have run";
    for (n, message) in messages[3..5].iter().enumerate() {
        let expected = format!("{interrupted}\nload \"{n}\" for the output so far");
        assert_eq!(message["content"], expected);
    }
    assert!(messages[3].get("result").is_none());
    assert_eq!(read(dir, "counter"), b"xyz");
    let artifacts: Vec<_> = (log(dir).iter())
        .filter_map(|r| r["message"].get("result"))
        .map(|r| r["artifact"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(artifacts, ["tool-0.bin", "tool-1.bin", "tool-2.bin"]);
    assert!(crate::command::path(dir, "session/tool-0.bin").exists());
    assert!(crate::command::path(dir, "session/tool-1.bin").exists());
}

#[test]
fn json_streams_reasoning_records_it_and_replays_it_from_the_session() {
    let stream = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"weighing options"},"finish_reason":null}]}),
        json!({"choices":[{"index":0,"delta":{"content":"finished"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    let (tmp, peer) = fixture(vec![response(&stream), response(&chat(None))], json!({}));
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    let events: Vec<Value> = (stdout(&output).lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let thought = |e: &Value| {
        e["event"]["data"]["data"]["type"] == "reasoning"
            && e["event"]["data"]["data"]["text"] == "weighing options"
    };
    assert!(events.iter().any(thought));
    // `--json` prints the record as the log keeps it.
    let printed = crate::command::printed(&output);
    let assistant = printed.iter().find(|e| e["message"]["role"] == "assistant");
    let assistant = assistant.unwrap();
    assert_eq!(assistant["message"]["content"], "finished");
    assert_eq!(assistant["message"]["reasoning"], "weighing options");
    assert!(log(tmp.path()).contains(assistant));
    // The next request replays the recorded trace verbatim.
    assert!(run_in(tmp.path()).status.success());
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let body = body(&requests[1]);
    let messages = body["messages"].as_array().unwrap();
    let assistant = messages.iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant["reasoning"], "weighing options");
}

/// Claude over OpenRouter: the cache marker goes in every request, the cache
/// counts reach the log, and the signed thinking goes back whole.
#[test]
fn claude_over_openrouter_sends_the_cache_marker_logs_its_counts_and_signed_thinking_back() {
    let thinking = |detail: Value| json!({"choices":[{"index":0,"delta":{"reasoning":detail["text"].as_str().unwrap_or(""),"reasoning_details":[detail]}}]});
    let text = |text: &str| json!({"type":"reasoning.text","text":text,"format":"anthropic-claude-v1","index":0});
    let signature = json!({"type":"reasoning.text","signature":"c3luLXNpZw==","format":"anthropic-claude-v1","index":0});
    let first = events(&[
        thinking(text("Let me ")),
        thinking(text("look.")),
        thinking(signature),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[call(0, "call-1", "true")]},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,
            "prompt_tokens_details":{"cached_tokens":800,"cache_write_tokens":150}}}),
    ]) + "data: [DONE]\n\n";
    let cache = json!({"cache_control":{"type":"ephemeral","ttl":"1h"}});
    let replies = vec![response(&first), response(&chat(None))];
    let (tmp, peer) = fixture(replies, json!({"extra_body":cache}));
    lh_testkit::succeeded(&run_in(tmp.path()));
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(body(request)["cache_control"], cache["cache_control"]);
    }
    assert_prefix_stable("chat_completions", &requests);
    let log = log(tmp.path());
    let usage = &of_type(&log, "attempt")[0]["usage"];
    assert_eq!(
        [&usage["cached_tokens"], &usage["cache_write_tokens"]],
        [800, 150]
    );
    // The fragments of one block go back as one, with its signature, in
    // place of the plain text.
    let reply = &body(&requests[1])["messages"][2];
    assert_eq!(reply["role"], "assistant");
    assert_eq!(
        reply["reasoning_details"],
        json!([{"type":"reasoning.text","text":"Let me look.","signature":"c3luLXNpZw==",
            "format":"anthropic-claude-v1","index":0}])
    );
    assert!(reply.get("reasoning").is_none(), "{reply}");
}

fn thought(sig: &str, end: Value) -> String {
    let detail = json!({"type":"reasoning.text","text":"hm","signature":sig,"index":0});
    let thinking = json!({"choices":[{"index":0,"delta":{"reasoning_details":[detail]}}]});
    events(&[
        thinking,
        json!({"choices":[{"index":0,"delta":end["delta"],
        "finish_reason":end["finish_reason"]}]}),
    ]) + "data: [DONE]\n\n"
}
/// Which assistant messages a request sends with their thinking.
fn signed(captured: &lh_testkit::Captured) -> Vec<bool> {
    let body = body(captured);
    let replies = body["messages"].as_array().unwrap().iter();
    (replies.filter(|m| m["role"] == "assistant"))
        .map(|m| m.get("reasoning_details").is_some())
        .collect()
}

/// Signed thinking goes back only while everything sent before it is
/// unchanged: new tools or an edit before two replies stop both.
#[test]
#[ignore = "gap: G04 live owner retains its config, policy and environment across submissions"]
fn signed_thinking_goes_back_only_while_what_came_before_is_unchanged() {
    let calls =
        json!({"delta":{"tool_calls":[call(0, "call-1", "true")]},"finish_reason":"tool_calls"});
    let text = json!({"delta":{"content":"done"},"finish_reason":"stop"});
    for change in ["none", "tools", "edit"] {
        let replies = vec![
            response(&thought("one", calls.clone())),
            response(&thought("two", text.clone())),
            response(&chat(None)),
        ];
        let (tmp, peer) = fixture(replies, json!({}));
        let dir = tmp.path();
        lh_testkit::succeeded(&run_in(dir));
        let mut profile: &[&str] = &[];
        match change {
            // A limit the shell tool's schema names, applied below.
            "tools" => {
                let mut config = config_of(dir);
                config["command_timeout_s"] = json!(61);
                write(&dir.join("config"), config);
                profile = &["--profile", "fixture"];
            }
            // As the edit view writes it: the first prompt changed, the rest
            // kept.
            "edit" => {
                let history = lh_host::session::history(
                    &crate::command::path(dir, "session"),
                    &lh_host::cancel::Flag::new(false),
                )
                .unwrap();
                let sources = &history.sources;
                let edit = json!({"type":"edit", "kind":"manual", "messages":[
                    sources[0], {"role":"user","content":"edited"},
                    sources[2], sources[3], sources[4]
                ]});
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(log_path(dir))
                    .unwrap();
                std::io::Write::write_all(&mut file, format!("{edit}\n").as_bytes()).unwrap();
            }
            _ => {}
        }
        lh_testkit::succeeded(&run_with(dir, "next message", profile));
        let requests = peer.finish();
        assert_eq!(requests.len(), 3, "{change}");
        assert_eq!(signed(&requests[1]), [true], "{change}");
        let kept = change == "none";
        assert_eq!(signed(&requests[2]), [kept, kept], "{change}");
        if kept {
            assert_prefix_stable("chat_completions", &requests);
        }
    }
}

/// A compaction keeps the summary but not what came before it: the summary's
/// thinking stops, and a reply after it goes back.
#[test]
#[ignore = "gap: G02 compaction trigger/tail/failure semantics differ"]
fn a_compacted_summary_does_not_send_its_thinking_back() {
    let text = |text: &str| json!({"delta":{"content":text},"finish_reason":"stop"});
    let replies = vec![
        reported("chat_completions", &thought("one", text("first")), 10000),
        response(&thought("sum", text("the summary"))),
        response(&thought("three", text("second"))),
        response(&chat(None)),
    ];
    let (tmp, peer) = fixture(replies, json!({"compact_threshold":10000}));
    lh_testkit::succeeded(&run_in(tmp.path()));
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    assert_eq!(kinds(&output, "compacting"), 1);
    lh_testkit::succeeded(&run_in(tmp.path()));
    let requests = peer.finish();
    assert_eq!(requests.len(), 4);
    // The compaction request sends the history as it was.
    assert_eq!(signed(&requests[1]), [true]);
    // After it, the summary goes without its thinking; the reply after the
    // summary with its own.
    assert_eq!(signed(&requests[2]), [false, false]);
    assert_eq!(signed(&requests[3]), [false, false, true]);
}

/// A provider's wait after 429 or 5xx: a retry waits at least that long; a wait
/// longer than the configured retry budget fails at once naming it, as does a
/// wait too long for a u64, naming the longest wait.
#[test]
fn a_provider_wait_is_kept_or_ends_the_call() {
    let busy = |status: &str, wait: &str| {
        format!(
            "HTTP/1.1 {status}\r\nRetry-After: {wait}\r\nRequest-Id: req-{wait}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    };
    let huge = "99999999999999999999";
    let replies = vec![
        busy("429 Too Many Requests", "3"),
        response(&chat(None)),
        busy("503 Unavailable", "9"),
        busy("429 Too Many Requests", huge),
    ];
    let (tmp, peer) = fixture(replies, json!({"retry_budget_s":5}));
    let dir = tmp.path();
    lh_testkit::succeeded(&run_in(dir));
    let attempt = of_type(&log(dir), "attempt")[0].clone();
    assert_eq!(attempt["retry_ms"], 3000);
    let detail =
        "HttpStatus · status 429 · retry after 3s · provider 429: request req-3 · request id req-3";
    assert_eq!(attempt["detail"], detail);
    let output = run_in(dir);
    assert_eq!(output.status.code(), Some(1));
    let stderr = stderr(&output);
    assert!(
        stderr.contains("retry after 9s") && stderr.contains("req-9"),
        "{stderr}"
    );
    assert_eq!(run_in(dir).status.code(), Some(1));
    assert_eq!(peer.finish().len(), 4);
    let attempt = of_type(&log(dir), "attempt").pop().unwrap().clone();
    assert!(attempt["retry_ms"].is_null(), "{attempt}");
    let detail = format!(
        "HttpStatus · status 429 · retry after 18446744073709551615s · provider 429: request req-{huge} · request id req-{huge}"
    );
    assert_eq!(attempt["detail"], detail);
}

fn error_reply(status: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .into_bytes()
}

#[test]
fn model_requests_are_not_capped_by_a_step_budget() {
    // The turn keeps going until the model stops calling tools.
    let call = |i| json!([call(0, &format!("call-{i}"), "sh -c 'printf x >> counter'")]);
    let mut replies: Vec<_> = (0..20).map(|i| response(&chat(Some(call(i))))).collect();
    replies.push(response(&chat(None)));
    let (tmp, peer) = fixture(replies, json!({}));
    lh_testkit::succeeded(&run(tmp.path(), "fixture"));
    assert_eq!(read(tmp.path(), "counter").len(), 20);
    assert_eq!(peer.finish().len(), 21);
}

fn answer(wire: &str, text: &str) -> Vec<u8> {
    let stream = stream(wire, None).replace("\"finished\"", &json!(text).to_string());
    reported(wire, &stream, 1)
}
fn reported(wire: &str, stream: &str, prompt: u64) -> Vec<u8> {
    let chat = wire == "chat_completions";
    let mut values: Vec<Value> = (stream.lines())
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let usage = json!({"input_tokens":prompt,"output_tokens":5});
    let count = values.len();
    let last = &mut values[count - 1];
    match wire {
        "chat_completions" => last["usage"] = json!({"prompt_tokens":prompt,"completion_tokens":5}),
        "openai_responses" => last["response"]["usage"] = usage,
        // Claude counts in `message_delta`, before `message_stop`.
        _ => values[count - 2]["usage"] = usage,
    }
    let done = if chat { "data: [DONE]\n\n" } else { "" };
    response(&(events(&values) + done))
}
/// A reply that calls `true` as call `id`, reporting 100 prompt tokens: past
/// a threshold of 100, the turn compacts after it.
fn work(wire: &str, id: &str) -> Vec<u8> {
    reported(
        wire,
        &stream(wire, Some(json!([call(0, id, "true")]))),
        10000,
    )
}
/// The roles and texts a request sends: on Responses, the system message is
/// the `instructions`; on Claude, the `system`.
fn sent(wire: &str, captured: &lh_testkit::Captured) -> Vec<(String, String)> {
    let body = body(captured);
    let (key, mut sent) = match wire {
        "chat_completions" => ("messages", Vec::new()),
        "anthropic_messages" => {
            let system = body["system"][0]["text"].as_str().unwrap().to_owned();
            ("messages", vec![("system".to_owned(), system)])
        }
        _ => {
            let instructions = body["instructions"].as_str().unwrap().to_owned();
            ("input", vec![("system".to_owned(), instructions)])
        }
    };
    let text = |content: &Value| match content.as_array() {
        Some(parts) => parts
            .iter()
            .map(|p| p["text"].as_str().unwrap_or(""))
            .collect(),
        None => content.as_str().unwrap_or("").to_owned(),
    };
    let items = body[key].as_array().unwrap().iter();
    sent.extend((items.filter(|item| item["role"].is_string())).map(|item| {
        (
            item["role"].as_str().unwrap().to_owned(),
            text(&item["content"]),
        )
    }));
    sent
}
fn last_sent(wire: &str, captured: &lh_testkit::Captured) -> String {
    sent(wire, captured).pop().unwrap().1
}
fn said(role: &str, text: &str) -> (String, String) {
    (role.into(), text.into())
}
fn failed_compaction(error: &str) -> String {
    format!(r#""type":"compacted","error":"{error}""#)
}
