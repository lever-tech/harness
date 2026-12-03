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
    let (tmp, peer) = fixture(replies, json!({"model":{"extra_body":cache}}));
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
    let reply = &body(&requests[1])["messages"][3];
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

/// A compaction keeps the summary but not what came before it: the summary's
/// thinking stops, and a reply after it goes back.
#[test]
fn a_compacted_summary_does_not_send_its_thinking_back() {
    let text = |text: &str| json!({"delta":{"content":text},"finish_reason":"stop"});
    let replies = vec![
        reported("chat_completions", &thought("one", text("first")), 10000),
        response(&thought("sum", text("the summary"))),
        response(&thought("three", text("second"))),
        response(&chat(None)),
    ];
    let (tmp, peer) = fixture(replies, json!({"model":{"compact_threshold":10000}}));
    lh_testkit::succeeded(&run_in(tmp.path()));
    let output = run_in(tmp.path());
    lh_testkit::succeeded(&output);
    assert_eq!(
        crate::command::printed(&output)
            .iter()
            .filter(|r| r["type"] == "edit")
            .count(),
        1
    );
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
