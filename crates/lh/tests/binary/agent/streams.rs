/// Chat and Responses continue a broken stream from the text it showed;
/// Claude has no reply to continue from, so a broken stream drops what it
/// showed and the retry sends the same request.
#[test]
fn broken_stream_continues_from_the_text_already_shown() {
    for wire in WIRES {
        let truncated = match wire {
            "chat_completions" => cut(json!({"content":"shown-text"})),
            "openai_responses" => events(&[
                json!({"type":"response.created","response":{"id":"response-fixture"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"m","role":"assistant","status":"in_progress","content":[]}}),
                json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"content_index":0,"delta":"shown-text"}),
            ]),
            _ => claude_cut(),
        };
        let replies = vec![response(&truncated), response(&stream(wire, None))];
        let (tmp, peer) = fixture(replies, json!({"model":{"provider":{"wire":wire}}}));
        let output = run_in(tmp.path());
        assert!(output.status.success(), "{wire}: {}", stderr(&output));
        assert_eq!(kinds(&output, "attempt"), 2, "{wire}");
        let requests = peer.finish();
        assert_eq!(requests.len(), 2, "{wire}");
        if wire == "anthropic_messages" {
            assert_eq!(kinds(&output, "dropped"), 1);
            assert_eq!(requests[0].body, requests[1].body);
            assert!(!logged(tmp.path()).contains("shown-text"));
            continue;
        }
        // The second attempt sends the shown text back as an assistant message.
        let body = body(&requests[1]);
        let input = body.get("messages").or(body.get("input")).unwrap();
        let last = input.as_array().unwrap().last().unwrap();
        assert_eq!(last["role"], "assistant", "{wire}");
        assert!(last.to_string().contains("shown-text"), "{wire}");
        let log = log(tmp.path());
        let assistant = answers(&log);
        assert_eq!(assistant.len(), 2, "{wire}");
        assert_eq!(assistant[0]["message"]["content"], "shown-text", "{wire}");
        assert!(assistant[0]["usage"].is_null());
    }
}
fn claude_cut() -> String {
    lh_testkit::named(&[
        json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"shown-text"}}),
    ])
}

/// Each retry drops what a broken Claude stream showed; with no retry left,
/// it fails, and nothing more is dropped.
#[test]
fn a_broken_claude_stream_out_of_retries_drops_nothing_more() {
    let replies = vec![response(&claude_cut()); 1 + RETRIES];
    let (tmp, peer) = fixture(replies, json!({"model":{"provider":{"wire":"anthropic_messages"}}}));
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    // Each retry follows a drop, the last attempt none: a drop comes after the
    // attempt it undoes, before the next request. The live follower may replay
    // earlier attempts' lines after the last one (ledger RT07, M16), each from
    // its `requested`, so only what precedes such a replay belongs to the last
    // attempt; the log's attempts count the retries.
    let stdout = stdout(&output);
    let types: Vec<String> = stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .map(|down| {
            let event = &down["event"];
            match event["type"].as_str() {
                Some("record") => event["data"]["record"]["type"].to_string(),
                Some("status") => event["data"]["phase"].to_string(),
                Some("live") => event["data"]["type"].to_string(),
                _ => Value::Null.to_string(),
            }
        })
        .collect();
    let last = types.iter().rposition(|t| t == "\"attempt\"").unwrap();
    assert!(types[..last].contains(&"\"dropped\"".into()), "{stdout}");
    let mut own = (types[last + 1..].iter()).take_while(|t| *t != "\"requested\"");
    assert!(!own.any(|t| t == "\"dropped\""), "{stdout}");
    let log = log(tmp.path());
    let retried: Vec<_> = (of_type(&log, "attempt").iter())
        .map(|r| !r["retry_ms"].is_null())
        .collect();
    assert_eq!(retried, [vec![true; RETRIES], vec![false]].concat());
    peer.finish();
}

#[test]
fn reasoning_only_truncation_continues() {
    let truncated = cut(json!({"reasoning":"half a thought"}));
    let (tmp, peer) = fixture(vec![response(&truncated), response(&chat(None))], json!({}));
    assert!(run_in(tmp.path()).status.success());
    let body = body(&peer.finish()[1]);
    let last = body["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["role"], "assistant");
    assert_eq!(last["reasoning"], "half a thought");
}

/// Blank final replies, and on Chat a completed reply of only a thought, are
/// retried with the same request, and neither the blank nor the thought kept.
#[test]
fn blank_final_replies_retry_without_changing_history_on_each_wire() {
    let thought = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"not a final answer","content":" \t"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    for wire in WIRES {
        let blank = match wire {
            "chat_completions" => response(&thought),
            _ => answer(wire, " \t\n "),
        };
        let replies = vec![answer(wire, ""), blank, answer(wire, "usable answer")];
        let (tmp, peer) = fixture(replies, json!({"model":{"provider":{"wire":wire}},"retry_budget_s":5}));
        lh_testkit::succeeded(&run(tmp.path(), "answer"));
        let requests = peer.stop();
        assert_eq!(requests.len(), 3, "{wire}");
        assert_eq!(requests[0].body, requests[1].body, "{wire}");
        assert_eq!(requests[1].body, requests[2].body, "{wire}");
        let log = log(tmp.path());
        let attempts = of_type(&log, "attempt");
        assert_eq!(attempts.len(), 3);
        for (attempt, floor) in attempts[..2].iter().zip([500, 1000]) {
            assert_eq!(attempt["error"], "EmptyResponse", "{wire}: {attempt}");
            assert!((floor..floor * 2).contains(&attempt["retry_ms"].as_u64().unwrap()));
        }
        assert!(attempts[2]["error"].is_null());
        let replies = answers(&log);
        assert_eq!(replies.len(), 1, "{wire}");
        assert_eq!(replies[0]["message"]["content"], "usable answer");
        assert!(replies[0]["message"]["reasoning"].is_null());
        assert!(!logged(tmp.path()).contains("not a final answer"));
    }
}
