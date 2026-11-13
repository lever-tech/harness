use super::*;
use crate::wire::{account, feed};
use lh_testkit::{Rng, fuzz};
fn tool() -> Vec<Value> {
    let prompt = include_str!("../../../../config/src/prompts/shell.md");
    vec![conversation::shell_schema(prompt, 60, &[], "")]
}
fn stream(values: &[Value]) -> String {
    let event = |value: &Value| {
        format!(
            "event: {}\ndata: {value}\n\n",
            value["type"].as_str().unwrap()
        )
    };
    values.iter().map(event).collect()
}
fn png() -> Media {
    let sha256 = "b".repeat(64);
    Media {
        kind: crate::media::Kind::Png,
        bytes: 10,
        width: 1,
        height: 1,
        sha256,
        name: None,
    }
}
fn result(id: &str, text: &str) -> Message {
    let result = conversation::ToolResult::new(conversation::Status::Exited);
    Message::tool(id.into(), result, text.into())
}
fn send_png(messages: &[Message]) -> Result<Request> {
    let mut urls = Urls::default();
    urls.insert(png().sha256, "data:image/png;base64,AAAA".into());
    let to = Target {
        model: "m",
        max_tokens: Some(8),
        ..Target::default()
    };
    request(&to, tool(), messages, &mut urls, lh_testkit::sha256)
}
fn sent(messages: &[Message]) -> Request {
    send(messages, CacheTtl::OneHour).unwrap()
}
fn start(content: Value) -> Value {
    json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant",
            "content":content,"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1,
            "cache_read_input_tokens":200,"cache_creation_input_tokens":30}}})
}
fn block(index: usize, start: Value, deltas: &[Value]) -> Vec<Value> {
    let delta = |delta| json!({"type":"content_block_delta","index":index,"delta":delta});
    let start = json!({"type":"content_block_start","index":index,"content_block":start});
    let stop = json!({"type":"content_block_stop","index":index});
    [vec![start], deltas.iter().map(delta).collect(), vec![stop]].concat()
}
fn end(reason: &str) -> [Value; 2] {
    [
        json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":7}}),
        json!({"type":"message_stop"}),
    ]
}
/// A reply that thinks, says something, and calls the shell.
fn calling() -> Vec<Value> {
    let mut values = vec![start(json!([])), json!({"type":"ping"})];
    let thinking = json!({"type":"thinking","thinking":"","signature":""});
    let thoughts = json!([{"type":"thinking_delta","thinking":"Let me"},
            {"type":"thinking_delta","thinking":" look."}, {"type":"signature_delta","signature":"c2ln"}]);
    values.extend(block(0, thinking, thoughts.as_array().unwrap()));
    values.push(json!({"type":"some_future_event"}));
    values.extend(block(
        1,
        json!({"type":"redacted_thinking","data":"ZGF0YQ=="}),
        &[],
    ));
    let text = [json!({"type":"text_delta","text":"ting."})];
    values.extend(block(2, json!({"type":"text","text":"Lis"}), &text));
    let call = json!({"type":"tool_use","id":"toolu_1","name":"shell","input":{}});
    let input = json!([{"type":"input_json_delta","partial_json":"{\"comm"},
            {"type":"input_json_delta","partial_json":"and\": \"ls\"}"}]);
    values.extend(block(3, call, input.as_array().unwrap()));
    values.extend(end("tool_use"));
    values
}
fn decode(values: &[Value]) -> (Decoder, Result<()>) {
    let mut decoder = Decoder::default();
    let result = feed(&mut decoder, stream(values).as_bytes(), 7);
    (decoder, result)
}
fn decoded(values: &[Value]) -> Result<ModelResult> {
    let (decoder, result) = decode(values);
    result.and_then(|()| decoder.result())
}
fn failure(values: &[Value]) -> &'static str {
    decoded(values).unwrap_err().name()
}
/// `reply` as the provider gave it to a request of `before`.
fn after(before: &[Message], mut reply: Message) -> Message {
    let sent = send(before, CacheTtl::OneHour).unwrap();
    if let Some(state) = &mut reply.provider_state {
        state.prefix = sent.prefix;
    }
    reply
}
fn send(messages: &[Message], cache_ttl: CacheTtl) -> Result<Request> {
    send_to(messages, Some(64), Some(Effort::High), cache_ttl)
}
fn send_to(
    messages: &[Message],
    max_tokens: Option<u32>,
    effort: Option<Effort>,
    cache_ttl: CacheTtl,
) -> Result<Request> {
    let to = Target {
        model: "claude",
        max_tokens,
        effort,
        cache_ttl,
        ..Target::default()
    };
    request(
        &to,
        tool(),
        messages,
        &mut Urls::default(),
        lh_testkit::sha256,
    )
}

#[test]
fn a_reply_keeps_its_blocks_verbatim_and_shows_its_thinking() {
    let (decoder, result) = decode(&calling());
    result.unwrap();
    assert_eq!(decoder.shown(), ("Listing.", "Let me look."));
    let reply = decoder.result().unwrap();
    let message = reply.message;
    assert_eq!(message.content.as_deref(), Some("Listing."));
    let call = Call::shell("toolu_1".into(), r#"{"command":"ls"}"#.into());
    assert_eq!(message.tool_calls, [call]);
    let state = message.provider_state.as_ref().unwrap();
    let output = json!([
        {"type":"thinking","thinking":"Let me look.","signature":"c2ln"},
        {"type":"redacted_thinking","data":"ZGF0YQ=="},
        {"type":"text","text":"Listing."},
        {"type":"tool_use","id":"toolu_1","name":"shell","input":{"command":"ls"}},
    ]);
    assert_eq!(json!(state.output), output);
    // The prompt counts the cache; `message_delta` updates the output.
    let usage = reply.usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (240, 7));
    assert_eq!(
        (usage.cached_tokens, usage.cache_write_tokens),
        (Some(200), Some(30))
    );
    validate_replay(&message).unwrap();
    assert_eq!(summary(state).as_deref(), Some("Let me look."));
}
#[test]
fn observed_semantic_stops_are_final_before_message_stop() {
    for (reason, expected, rejected) in [
        ("max_tokens", "IncompleteResponse", true),
        ("refusal", "ProviderRefusal", true),
        ("end_turn", "IncompleteStream", false),
        ("tool_use", "IncompleteStream", false),
    ] {
        let text = block(0, json!({"type":"text","text":"hi"}), &[]);
        let values = [vec![start(json!([]))], text, end(reason).to_vec()].concat();
        let (decoder, decoded) = decode(&values[..values.len() - 1]);
        decoded.unwrap();
        assert!(!decoder.terminal());
        assert_eq!(decoder.rejection().is_some(), rejected);
        assert_eq!(decoder.result().unwrap_err().name(), expected);
    }
}

fn details(
    values: &[Value],
    accounting: bool,
) -> (std::result::Result<(), String>, bool, Option<String>) {
    let bytes = stream(values);
    let mut decoder = Decoder::default();
    let result = if accounting {
        account(&mut decoder, bytes.as_bytes()).map_err(|error| error.name().into())
    } else {
        match feed(&mut decoder, bytes.as_bytes(), 7) {
            // `feed` stops at a terminator or an error; an unfinished stream is
            // incomplete, as `account` already reports at EOF.
            Ok(()) if !decoder.terminal() => Err("IncompleteStream".into()),
            other => other.map_err(|error| error.name().into()),
        }
    };
    (
        result,
        decoder.terminal(),
        decoder.rejection().map(|e| e.name().into()),
    )
}

fn accounted(values: &[Value]) -> std::result::Result<(), String> {
    details(values, true).0
}

fn verdict(values: &[Value]) -> std::result::Result<(), String> {
    details(values, false).0
}

#[test]
fn accounting_rejects_stop_sequence() {
    let values = [vec![start(json!([]))], end("stop_sequence").to_vec()].concat();
    assert_eq!(accounted(&values).unwrap_err(), "InvalidStream");
    assert_eq!(verdict(&values).unwrap_err(), "InvalidStream");
}

#[test]
fn accounting_names_an_empty_reason_incomplete() {
    let values = [vec![start(json!([]))], end("").to_vec()].concat();
    assert_eq!(accounted(&values).unwrap_err(), "IncompleteResponse");
    assert_eq!(verdict(&values).unwrap_err(), "IncompleteResponse");
}

#[test]
fn accounting_records_an_error_failure() {
    let error = json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}});
    let mut decoder = Decoder::default();
    let result = account(&mut decoder, stream(&[start(json!([])), error]).as_bytes());
    assert_eq!(result.unwrap_err().name(), "ProviderError");
    assert_eq!(decoder.failure(), Some("Overloaded"));
}

#[test]
fn reply_and_accounting_agree_on_sequence_verdicts() {
    let text = block(0, json!({"type":"text","text":"hi"}), &[]);
    let error = json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}});
    let cases: Vec<(&str, Vec<Value>)> = vec![
            (
                "valid",
                [vec![start(json!([]))], text.clone(), end("end_turn").to_vec()].concat(),
            ),
            (
                "double start",
                [vec![start(json!([])), start(json!([]))], end("end_turn").to_vec()].concat(),
            ),
            (
                "block before start",
                [text.clone(), end("end_turn").to_vec()].concat(),
            ),
            (
                "overlapping blocks",
                [
                    vec![
                        start(json!([])),
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
                    ],
                    end("end_turn").to_vec(),
                ]
                .concat(),
            ),
            (
                "bad index order",
                [
                    vec![
                        start(json!([])),
                        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
                    ],
                    end("end_turn").to_vec(),
                ]
                .concat(),
            ),
            (
                "block after stop",
                [
                    vec![start(json!([]))],
                    end("end_turn")[..1].to_vec(),
                    block(0, json!({"type":"text","text":"late"}), &[]),
                ]
                .concat(),
            ),
            ("missing stop", vec![start(json!([]))]),
            (
                "stop_sequence",
                [vec![start(json!([]))], end("stop_sequence").to_vec()].concat(),
            ),
            (
                "empty reason",
                [vec![start(json!([]))], end("").to_vec()].concat(),
            ),
            (
                "error",
                [vec![start(json!([])), error.clone()]].concat(),
            ),
        ];
    for (name, values) in cases {
        assert_eq!(details(&values, false), details(&values, true), "{name}");
    }
}

#[test]
fn a_seeded_walk_agrees_on_sequence_verdicts() {
    let mut rng = Rng::new(0x5eed);
    let reasons = [
        "end_turn",
        "tool_use",
        "max_tokens",
        "refusal",
        "stop_sequence",
        "",
    ];
    for _ in 0..64 {
        let mut values = vec![start(json!([]))];
        let mut open: Option<usize> = None;
        let mut next = 0;
        for _ in 0..rng.below(256) {
            let event = match rng.below(9) {
                0 => json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
                1 | 2 if open.is_none() && next < 3 => {
                    let index = next;
                    next += 1;
                    open = Some(index);
                    json!({"type":"content_block_start","index":index,
                            "content_block":{"type":"text","text":""}})
                }
                1 | 2 => json!({"type":"content_block_start","index":rng.below(4),
                        "content_block":{"type":"text","text":""}}),
                3 | 4 => match open {
                    Some(index) => json!({"type":"content_block_delta","index":index,
                            "delta":{"type":"text_delta","text":"x"}}),
                    None => json!({"type":"content_block_delta","index":rng.below(4),
                            "delta":{"type":"text_delta","text":"x"}}),
                },
                5 => match open.take() {
                    Some(index) => json!({"type":"content_block_stop","index":index}),
                    None => json!({"type":"content_block_stop","index":rng.below(4)}),
                },
                6 => json!({"type":"message_delta","delta":{"stop_reason":rng.pick(&reasons)},
                        "usage":{"output_tokens":1}}),
                7 => json!({"type":"message_stop"}),
                8 => json!({"type":"ping"}),
                _ => unreachable!(),
            };
            values.push(event);
        }
        assert_eq!(verdict(&values), accounted(&values), "{values:?}");
    }
}

#[test]
fn broken_or_unfinished_replies_fail_by_name() {
    let text = |text: &str| block(0, json!({"type":"text","text":text}), &[]);
    let ended = |text, reason: &str| [vec![start(json!([]))], text, end(reason).to_vec()].concat();
    let reply = |reason: &str| ended(text("hi"), reason);
    let error = json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}});
    let server = block(0, json!({"type":"server_tool_use"}), &[]);
    assert!(decoded(&reply("end_turn")).is_ok());
    let cases = [
        (reply("refusal"), "ProviderRefusal"),
        (reply("max_tokens"), "IncompleteResponse"),
        (reply("pause_turn"), "IncompleteResponse"),
        (reply("stop_sequence"), "InvalidStream"),
        // Calls must come with `tool_use`, and only with it.
        (reply("tool_use"), "InconsistentFinish"),
        (reply("end_turn")[..4].to_vec(), "IncompleteStream"),
        (
            [vec![start(json!([]))], text("hi"), text("hi")].concat(),
            "InvalidStream",
        ),
        (
            [vec![start(json!([]))], server].concat(),
            "UnsupportedResponseItem",
        ),
        (ended(text(""), "end_turn"), "EmptyResponse"),
        (ended(text(" \n"), "end_turn"), "EmptyResponse"),
        (vec![start(json!([])), error.clone()], "ProviderError"),
    ];
    for (values, name) in cases {
        assert_eq!(failure(&values), name, "{values:?}");
    }
    let (decoder, _) = decode(&[start(json!([])), error]);
    assert_eq!(decoder.failure(), Some("Overloaded"));
    // An event's name must be its type.
    let mut decoder = Decoder::default();
    let named = "event: ping\ndata: {\"type\":\"message_stop\"}\n\n";
    let error = feed(&mut decoder, named.as_bytes(), 64).unwrap_err();
    assert_eq!(error.name(), "InvalidStream");
}
#[test]
fn a_request_marks_the_cache_and_needs_a_limit() {
    let messages = [
        Message::text(Role::System, "Be brief.".into()),
        Message::text(Role::User, "hi".into()),
    ];
    let body = sent(&messages).body;
    let marker = json!({"type":"ephemeral","ttl":"1h"});
    let mut shell = tool().remove(0);
    let schema = shell.as_object_mut().unwrap().remove("parameters").unwrap();
    shell["input_schema"] = schema;
    assert_eq!(
        body,
        json!({
            "model":"claude","max_tokens":64,"stream":true,"tools":[shell],
            "system":[{"type":"text","text":"Be brief.","cache_control":marker}],
            "messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}],
            "cache_control":marker,"output_config":{"effort":"high"},
        })
    );
    let body = send(&messages, CacheTtl::FiveMinutes).unwrap().body;
    assert_eq!(body["cache_control"], json!({"type":"ephemeral"}));
    // Without a system prompt there is no `system`.
    assert!(sent(&messages[1..]).body.get("system").is_none());
    let error = send_to(&messages, None, None, CacheTtl::OneHour).unwrap_err();
    assert_eq!(error.name(), "InvalidConfig");
    assert!(error.to_string().contains("max_tokens"));
    let mut late = messages.to_vec();
    late.push(Message::text(Role::System, "more".into()));
    let error = send(&late, CacheTtl::OneHour).unwrap_err();
    assert_eq!(error.name(), "InvalidTranscript");
}
#[test]
fn thinking_goes_back_only_after_the_history_it_came_after() {
    let system = Message::text(Role::System, "Be brief.".into());
    let user = Message::text(Role::User, "list".into());
    let mut history = vec![system, user];
    let reply = decoded(&calling()).unwrap().message;
    history.push(after(&history, reply));
    history.push(result("toolu_1", "a b"));
    let first = sent(&history);
    let wired = &first.body["messages"];
    assert_eq!(first.unsent, 0);
    let output = &history[2].provider_state.as_ref().unwrap().output;
    assert_eq!(wired[1]["content"], json!(output));
    let results = json!([{"type":"tool_result","tool_use_id":"toolu_1","content":"a b"}]);
    assert_eq!(wired[2], json!({"role":"user","content":results}));
    // The next request extends this one byte for byte.
    history.push(after(
        &history,
        Message::text(Role::Assistant, "done".into()),
    ));
    history.push(Message::text(Role::User, "more".into()));
    let (next, was) = (
        sent(&history).body["messages"].to_string(),
        wired.to_string(),
    );
    assert!(next.starts_with(&was[..was.len() - 1]));
    // An edit before the reply drops its thinking, and says so.
    history[1].content = Some("list all".into());
    let edited = sent(&history);
    assert_eq!(edited.unsent, 1);
    let unsealed = json!([
        {"type":"text","text":"Listing."},
        {"type":"tool_use","id":"toolu_1","name":"shell","input":{"command":"ls"}},
    ]);
    assert_eq!(edited.body["messages"][1]["content"], unsealed);
    // So do new instructions; a reply without thinking is not counted.
    history[1].content = Some("list".into());
    history[0].content = Some("Be terse.".into());
    assert_eq!(sent(&history).unsent, 1);
}
#[test]
fn an_edited_reply_keeps_its_thinking_before_new_text() {
    let user = Message::text(Role::User, "list".into());
    let mut history = vec![user];
    let reply = decoded(&calling()).unwrap().message;
    let mut reply = after(&history, reply);
    let state = Wire::AnthropicMessages.edited(reply.provider_state.as_ref().unwrap());
    let state = state.unwrap();
    assert_eq!(state.output.len(), 2);
    assert_eq!(state.prefix, reply.provider_state.as_ref().unwrap().prefix);
    reply.provider_state = Some(state);
    reply.content = Some("Edited.".into());
    reply.tool_calls.clear();
    validate_replay(&reply).unwrap();
    history.push(reply);
    let body = sent(&history).body;
    let content = &body["messages"][1]["content"];
    assert_eq!(content[1]["type"], "redacted_thinking");
    assert_eq!(content[2], json!({"type":"text","text":"Edited."}));
    assert_eq!(content.as_array().unwrap().len(), 3);
    // Without thinking, nothing is kept.
    let text = Replay::new(
        Wire::AnthropicMessages,
        vec![json!({"type":"text","text":"x"})],
    );
    assert!(Wire::AnthropicMessages.edited(&text).is_none());
}
#[test]
fn empty_assistant_projections_are_omitted_without_empty_result_batches() {
    for text in ["", " \n"] {
        let empty = Message::text(Role::Assistant, text.into());
        let list = vec![Message::text(Role::User, "list".into())];
        for mut history in [list, called(&["c".into()])] {
            let before = sent(&history).body;
            history.push(empty.clone());
            let again = sent(&history);
            assert_eq!((again.body, again.unsent), (before, 0));
            history.push(Message::text(Role::Assistant, "answer".into()));
            history.push(Message::text(Role::User, "more".into()));
            let body = sent(&history).body;
            let messages = body["messages"].as_array().unwrap();
            assert_eq!(messages.last().unwrap()["role"], "user");
            let blocks = |m: &Value| m["content"].as_array().unwrap().clone();
            assert!(messages.iter().all(|m| !blocks(m).is_empty()));
            let blocks = messages.iter().flat_map(blocks);
            let results = blocks.filter(|b| b["type"] == "tool_result").count();
            let called = history.iter().any(|m| m.role == Role::Tool);
            assert_eq!(results, usize::from(called));
        }
    }
}

#[test]
fn thinking_only_projection_is_kept_until_its_prefix_changes() {
    let mut history = vec![Message::text(Role::User, "list".into())];
    let mut reply = after(&history, decoded(&calling()).unwrap().message);
    let state = reply.provider_state.as_ref().unwrap();
    reply.provider_state = Wire::AnthropicMessages.edited(state);
    reply.content = Some(String::new());
    reply.tool_calls.clear();
    history.push(reply);
    history.push(Message::text(Role::User, "more".into()));
    let kept = sent(&history);
    assert_eq!(kept.unsent, 0);
    assert_eq!(
        kept.body["messages"][1]["content"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    history[0].content = Some("changed".into());
    let omitted = sent(&history);
    assert_eq!(omitted.unsent, 1);
    let messages = omitted.body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(messages.iter().all(|m| m["role"] == "user"));
}
#[test]
fn blank_text_is_not_sent_back() {
    let mut reply = decoded(&calling()).unwrap().message;
    // A blank line before a call; the API refuses a blank text block.
    reply.provider_state.as_mut().unwrap().output[2]["text"] = "\n\n".into();
    reply.content = Some("\n\n".into());
    let history = [
        Message::text(Role::User, "list".into()),
        reply,
        result("toolu_1", "a b"),
    ];
    let body = sent(&history).body;
    let call = json!({"type":"tool_use","id":"toolu_1","name":"shell","input":{"command":"ls"}});
    assert_eq!(body["messages"][1]["content"], json!([call]));
}
#[test]
fn a_state_that_differs_from_its_message_is_refused() {
    let reply = decoded(&calling()).unwrap().message;
    let mut changed = reply.clone();
    changed.content = Some("other".into());
    let mut unsigned = reply.clone();
    let thinking = vec![json!({"type":"thinking","thinking":"x"})];
    unsigned.provider_state = Some(Replay::new(Wire::AnthropicMessages, thinking));
    let mut user = Message::text(Role::User, "hi".into());
    user.provider_state = reply.provider_state.clone();
    for message in [changed, unsigned, user] {
        let error = validate_replay(&message).unwrap_err();
        assert_eq!(error.name(), "IncompatibleContinuation");
    }
}
#[test]
fn tool_results_and_their_files_go_in_one_user_message() {
    let mut messages = called(&["c1".into(), "c2".into()]);
    messages[2].content = Some("exit 0".into());
    messages[2].files = vec![png()];
    messages[3].content = Some(String::new());
    let body = send_png(&messages).unwrap().body;
    let wired = body["messages"].as_array().unwrap();
    assert_eq!(wired.len(), 3);
    let uses = json!([
        {"type":"tool_use","id":"c1","name":"shell","input":{}},
        {"type":"tool_use","id":"c2","name":"shell","input":{}},
    ]);
    assert_eq!(wired[1]["content"], uses);
    let source = json!({"type":"base64","media_type":"image/png","data":"AAAA"});
    let content = json!([
        {"type":"tool_result","tool_use_id":"c1","content":"exit 0"},
        {"type":"tool_result","tool_use_id":"c2"},
        {"type":"text","text":"call c1: image/png 1x1, 10 bytes"},
        {"type":"image","source":source},
    ]);
    assert_eq!(wired[2], json!({"role":"user","content":content}));
    assert!(body.get("output_config").is_none());
}
/// A reply that calls `ids`, after a user message, and their results.
fn called(ids: &[String]) -> Vec<Message> {
    let mut reply = Message::text(Role::Assistant, String::new());
    reply.tool_calls = ids
        .iter()
        .map(|id| Call::shell(id.clone(), "{}".into()))
        .collect();
    let results = ids.iter().map(|id| result(id, "ok"));
    let start = [Message::text(Role::User, "go".into()), reply];
    start.into_iter().chain(results).collect()
}
/// The call IDs a request sends, in its `tool_use` and its `tool_result`
/// blocks.
fn sent_ids(body: &Value) -> (Vec<String>, Vec<String>) {
    let ids = |message: &Value, key: &str| -> Vec<String> {
        let blocks = message["content"].as_array().unwrap().iter();
        blocks
            .filter_map(|block| block[key].as_str().map(String::from))
            .collect()
    };
    let messages = &body["messages"];
    (ids(&messages[1], "id"), ids(&messages[2], "tool_use_id"))
}
#[test]
fn call_ids_go_as_claude_takes_them_in_use_and_result() {
    let claude = |id: &str| {
        (1..=64).contains(&id.len())
            && (id.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    let plain = ["a", "Z", "0", "_", "-"];
    let other = [
        ".",
        ":",
        "functions.shell:0",
        "call_",
        "lh_",
        "é",
        "🙂",
        " ",
        "/",
        "\t",
    ];
    let seen = std::cell::RefCell::new(std::collections::HashMap::new());
    fuzz!(300, |rng| {
        let mut ids: Vec<String> = Vec::new();
        for _ in 0..rng.range(1..=4) {
            // Plain IDs on both sides of 64 bytes, or any the log takes.
            let mut id: String = match rng.chance(40) {
                true => (0..rng.range(1..=80)).map(|_| *rng.pick(&plain)).collect(),
                false => (0..rng.range(1..=40))
                    .map(|_| *rng.pick(&[&plain[..], &other[..]].concat()))
                    .collect(),
            };
            while id.len() > 256 {
                id.pop();
            }
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        let messages = called(&ids);
        let body = sent(&messages).body;
        assert_eq!(sent(&messages).body, body);
        let (uses, results) = sent_ids(&body);
        assert_eq!(uses, results);
        assert_eq!(uses.len(), ids.len());
        for (id, sent) in ids.iter().zip(&uses) {
            assert!(claude(sent), "{id:?} went as {sent:?}");
            // Unchanged exactly when Claude takes it and it is not a hash.
            let kept = claude(id) && !id.starts_with("lh_");
            assert_eq!(sent == id, kept, "{id:?} went as {sent:?}");
            let mut seen = seen.borrow_mut();
            let first = seen.entry(sent.clone()).or_insert_with(|| id.clone());
            assert_eq!(first, id, "two IDs went as {sent:?}");
        }
    });
}
#[test]
fn a_chat_call_id_goes_to_claude_hashed_and_a_hash_lookalike_is_hashed_again() {
    let mut messages = called(&["functions.shell:0".into()]);
    messages[2].files = vec![png()];
    let png = send_png(&messages).unwrap();
    let (uses, results) = sent_ids(&png.body);
    assert_eq!(uses, ["lh_0e09fe379e5a69a5"]);
    assert_eq!(results, uses);
    let label = &png.body["messages"][2]["content"][1]["text"];
    assert_eq!(label, "call lh_0e09fe379e5a69a5: image/png 1x1, 10 bytes");
    let messages = called(&["functions.shell:0".into(), "lh_0e09fe379e5a69a5".into()]);
    let (uses, results) = sent_ids(&sent(&messages).body);
    assert_eq!(uses, ["lh_0e09fe379e5a69a5", "lh_c5136db9eb11ec73"]);
    assert_eq!(results, uses);
}
