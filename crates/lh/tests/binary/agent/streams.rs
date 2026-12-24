/// Every wire keeps what a broken stream showed, and its retry goes on from
/// it with the note after it, so no backend sees a trailing assistant turn.
#[test]
fn broken_stream_keeps_shown_text_and_retries_from_it_on_every_wire() {
    std::thread::scope(|scope| {
        for wire in WIRES {
            scope.spawn(move || {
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
                assert_eq!(kinds(&output, "request"), 2, "{wire}");
                let requests = peer.finish();
                assert_eq!(requests.len(), 2, "{wire}");
                assert_eq!(kinds(&output, "discarded"), 0, "{wire}");
                assert!(!sent_text(&requests[0]).contains("shown-text"), "{wire}");
                assert!(sent_text(&requests[1]).contains("shown-text"), "{wire}");
                assert!(sent_text(&requests[1]).contains(CONTINUED), "{wire}");
                assert!(logged(tmp.path()).contains("shown-text"), "{wire}");
            });
        }
    });
}
const CONTINUED: &str = "stopped before it was complete";
fn sent_text(request: &lh_testkit::Captured) -> String {
    String::from_utf8_lossy(&request.body).into_owned()
}
fn claude_cut() -> String {
    lh_testkit::named(&[
        json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"shown-text"}}),
    ])
}

/// Each attempt of a broken Claude stream keeps what it showed, and with no
/// retry left the turn fails; nothing is dropped.
#[test]
fn a_broken_claude_stream_keeps_each_attempts_text_until_retries_run_out() {
    let replies = vec![response(&claude_cut()); 1 + RETRIES];
    let (tmp, peer) = fixture(replies, json!({"model":{"provider":{"wire":"anthropic_messages"}}}));
    let output = run_in(tmp.path());
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(kinds(&output, "discarded"), 0, "{}", stdout(&output));
    let log = log(tmp.path());
    let retried: Vec<_> = (of_type(&log, "attempt").iter())
        .map(|r| !r["retry_ms"].is_null())
        .collect();
    assert_eq!(retried, [vec![true; RETRIES], vec![false]].concat());
    let kept = answers(&log).into_iter();
    let kept = kept.filter(|r| r["message"]["content"] == "shown-text");
    assert_eq!(kept.count(), 1 + RETRIES);
    peer.finish();
}

#[test]
fn reasoning_only_truncation_keeps_the_thought_and_goes_on_from_it() {
    let truncated = cut(json!({"reasoning":"half a thought"}));
    let (tmp, peer) = fixture(vec![response(&truncated), response(&chat(None))], json!({}));
    let output = run_in(tmp.path());
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(kinds(&output, "discarded"), 0);
    let requests = peer.finish();
    assert_eq!(requests.len(), 2);
    let retry = lh_testkit::body(&requests[1]);
    let messages = retry["messages"].as_array().unwrap();
    let thought = &messages[messages.len() - 2];
    assert_eq!(thought["role"], "assistant");
    assert_eq!(thought["reasoning"], "half a thought");
    assert!(sent_text(&requests[1]).contains(CONTINUED));
    assert!(logged(tmp.path()).contains("half a thought"));
}

/// Blank final replies are retried with the same request and nothing kept.
/// On Chat a completed reply of only a thought is kept, and gone on from once
/// with no wait.
#[test]
fn blank_final_replies_retry_and_a_lone_thought_is_gone_on_from_on_each_wire() {
    let thought = events(&[
        json!({"choices":[{"index":0,"delta":{"reasoning":"not a final answer","content":" \t"},"finish_reason":"stop"}]}),
    ]) + "data: [DONE]\n\n";
    std::thread::scope(|scope| {
        for wire in WIRES {
            let thought = thought.clone();
            scope.spawn(move || {
                let chat = wire == "chat_completions";
                let blank = match wire {
                    "chat_completions" => response(&thought),
                    _ => answer(wire, " \t\n "),
                };
                let replies = vec![answer(wire, ""), blank, answer(wire, "usable answer")];
                let (tmp, peer) = fixture(
                    replies,
                    json!({"model":{"provider":{"wire":wire}},"retry_budget_s":5}),
                );
                lh_testkit::succeeded(&run(tmp.path(), "answer"));
                let requests = peer.stop();
                assert_eq!(requests.len(), 3, "{wire}");
                assert_eq!(requests[0].body, requests[1].body, "{wire}");
                let log = log(tmp.path());
                let attempts = of_type(&log, "attempt");
                assert_eq!(attempts.len(), 3);
                assert_eq!(attempts[0]["error"], "EmptyResponse", "{wire}");
                assert!((500..1000).contains(&attempts[0]["retry_ms"].as_u64().unwrap()));
                match chat {
                    true => {
                        assert_eq!(attempts[1]["error"], "ReasoningOnly", "{wire}");
                        assert_eq!(attempts[1]["retry_ms"], 0, "{wire}");
                        assert!(sent_text(&requests[2]).contains("not a final answer"));
                        assert!(sent_text(&requests[2]).contains(CONTINUED));
                    }
                    false => {
                        assert_eq!(attempts[1]["error"], "EmptyResponse", "{wire}");
                        assert!((1000..2000).contains(&attempts[1]["retry_ms"].as_u64().unwrap()));
                        assert_eq!(requests[1].body, requests[2].body, "{wire}");
                    }
                }
                assert!(attempts[2]["error"].is_null());
                let replies = answers(&log);
                let last = replies.last().unwrap();
                assert_eq!(last["message"]["content"], "usable answer");
                assert!(last["message"]["reasoning"].is_null());
                assert_eq!(replies.len(), if chat { 2 } else { 1 }, "{wire}");
                assert_eq!(
                    logged(tmp.path()).contains("not a final answer"),
                    chat,
                    "{wire}"
                );
            });
        }
    });
}

/// A server that streams its reasoning as `reasoning_content` may read only
/// that back: the thought of a reply that broke off returns under that name.
#[test]
fn a_broken_replys_thought_goes_back_under_the_field_it_came_in() {
    let truncated = cut(json!({"reasoning_content":"half a thought"}));
    let (tmp, peer) = fixture(vec![response(&truncated), response(&chat(None))], json!({}));
    let output = run_in(tmp.path());
    assert!(output.status.success(), "{}", stderr(&output));
    let requests = peer.finish();
    let retry = lh_testkit::body(&requests[1]);
    let messages = retry["messages"].as_array().unwrap();
    let thought = &messages[messages.len() - 2];
    assert_eq!(thought["reasoning_content"], "half a thought");
    assert!(thought.get("reasoning").is_none(), "{thought}");
}
