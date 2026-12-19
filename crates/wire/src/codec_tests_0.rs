use super::*;
use crate::conversation::Call;
use crate::conversation::{ToolResult, User};
use crate::error::Error;
use lh_testkit::{Pieces, Rng, fuzz};
use std::io::BufReader;

pub(crate) fn target<'a>(endpoint: &'a str, model: &'a str) -> Target<'a> {
    Target {
        endpoint,
        model,
        max_tokens: Some(64),
        effort: None,
        cache_key: "key",
        cache_ttl: CacheTtl::OneHour,
        dialect: Dialect::Standard,
    }
}
fn send_with(wire: Wire, to: &Target, messages: &[Message], urls: &Urls) -> Request {
    request(wire, to, Vec::new(), messages, urls, lh_testkit::sha256).unwrap()
}
fn send(wire: Wire, endpoint: &str, model: &str, messages: &[Message]) -> Request {
    send_with(
        wire,
        &target(endpoint, model),
        messages,
        &Urls::default(),
    )
}
fn send_a(wire: Wire, messages: &[Message]) -> Request {
    send(wire, "https://a", "m", messages)
}
fn record(message: &mut Assistant, first: &Request) {
    let state = message.provider_state.as_mut().unwrap();
    (state.endpoint, state.model) = ("https://a".into(), "m".into());
    state.prefix.clone_from(&first.prefix);
}
/// The system rules and the user's "go".
fn opening() -> Vec<Message> {
    vec![
        Message::system("rules".into()),
        Message::user("go".into()),
    ]
}
fn sealed_reply(wire: Wire, output: Value) -> Assistant {
    Assistant {
        provider_state: Some(Replay::new(wire, serde_json::from_value(output).unwrap())),
        ..Assistant::text("answer".into())
    }
}
/// The reply at `at`, to change.
fn reply_at(history: &mut [Message], at: usize) -> &mut Assistant {
    match &mut history[at] {
        Message::Assistant(reply) => reply,
        other => unreachable!("{other:?}"),
    }
}
fn len(value: &Value) -> usize {
    value.as_array().unwrap().len()
}

#[test]
fn the_reserved_fields_are_those_the_harness_writes() {
    let chat = "messages stream_options max_tokens reasoning_effort extra_body";
    let responses = "instructions input store include parallel_tool_calls max_output_tokens reasoning prompt_cache_key";
    let anthropic = "system messages max_tokens output_config cache_control";
    let gemini = "input store system_instruction generation_config";
    for (wire, fields) in [
        (Wire::ChatCompletions, chat),
        (Wire::OpenaiResponses, responses),
        (Wire::AnthropicMessages, anthropic),
        (Wire::GeminiInteractions, gemini),
    ] {
        for field in fields.split(' ').chain(["model", "stream", "tools"]) {
            assert!(reserved(wire, field), "{field}");
        }
        for field in ["provider", "metadata", "temperature", ""] {
            assert!(!reserved(wire, field), "{field}");
        }
    }
    assert!(!reserved(Wire::ChatCompletions, "input"));
    assert!(!reserved(Wire::OpenaiResponses, "messages"));
    // A Claude profile turns thinking on itself.
    assert!(!reserved(Wire::AnthropicMessages, "thinking"));
}

#[test]
fn a_tool_call_after_a_final_answer_goes_on_each_wire() {
    // A final answer, then a call with no content and its result: what a
    // next turn can say once the earlier one ended.
    let call = Assistant {
        tool_calls: vec![Call::shell("lh-call-1".into(), r#"{"command":"true"}"#.into())],
        ..Assistant::default()
    };
    let result = ToolResult::exited(0);
    let messages = [
        Message::system("system".into()),
        Message::user("delegate".into()),
        Message::assistant("final".into()),
        call.into(),
        Message::tool("lh-call-1".into(), result, "done".into()),
    ];
    let body = |wire: Wire| send(wire, "http://127.0.0.1:1", "m", &messages).body;
    // Chat: the call alone, without content.
    let chat = &body(Wire::ChatCompletions)["messages"];
    assert_eq!(chat[2], json!({"role":"assistant","content":"final"}));
    assert_eq!(chat[3].get("content"), None);
    assert_eq!(chat[3]["tool_calls"][0]["id"], "lh-call-1");
    assert_eq!(chat[4]["tool_call_id"], "lh-call-1");
    // Responses: the call as its own item after the answer.
    let input = &body(Wire::OpenaiResponses)["input"];
    assert_eq!(input[1]["content"], "final");
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[2]["call_id"], "lh-call-1");
    assert_eq!(input[3]["type"], "function_call_output");
    // Claude: two assistant turns in a row, which it reads as one; the
    // call's turn is never empty.
    let claude = &body(Wire::AnthropicMessages)["messages"];
    assert_eq!(
        claude[1]["content"],
        json!([{"type":"text","text":"final"}])
    );
    assert_eq!(claude[2]["role"], "assistant");
    assert_eq!(claude[2]["content"][0]["type"], "tool_use");
    assert_eq!(len(&claude[2]["content"]), 1);
    assert_eq!(claude[3]["content"][0]["tool_use_id"], "lh-call-1");
}

#[test]
fn provider_state_goes_back_only_to_where_it_came_from() {
    let mut reply = sealed_reply(
        Wire::OpenaiResponses,
        json!([
            {"type":"reasoning","id":"r","summary":[],"encrypted_content":"x"},
            {"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"answer"}]},
        ]),
    );
    let state = reply.provider_state.as_mut().unwrap();
    (state.endpoint, state.model) = ("https://a".into(), "m".into());
    let messages = [Message::user("hi".into()), reply.into()];
    let sent = send(Wire::OpenaiResponses, "https://a", "m", &messages);
    assert_eq!(sent.body["input"][1]["type"], "reasoning");
    assert_eq!(sent.unsent, 0);
    // Elsewhere the reply goes as its text, without its reasoning.
    let sent = send(Wire::OpenaiResponses, "https://b", "m", &messages);
    assert_eq!(sent.body["input"][1]["content"], "answer");
    assert_eq!(len(&sent.body["input"]), 2);
    assert_eq!(sent.unsent, 1);
    let sent = send(Wire::ChatCompletions, "https://a", "m", &messages);
    assert_eq!(sent.body["messages"][1]["content"], "answer");
    assert_eq!(sent.unsent, 1);
}

#[test]
fn a_recorded_state_is_checked_by_the_wire_that_wrote_it() {
    let details = json!([{"type":"reasoning.text","text":"t","signature":"s"}]);
    let responses = json!([{"type":"reasoning","id":"r","summary":[],"encrypted_content":"x"}]);
    // Each state is checked as its own wire's.
    assert!(super::check(&sealed_reply(Wire::ChatCompletions, details.clone())).is_ok());
    assert!(super::check(&sealed_reply(Wire::OpenaiResponses, responses)).is_ok());
    // A state marked as Claude's is checked as Claude's, so a chat-shaped
    // one fails.
    assert!(super::check(&sealed_reply(Wire::AnthropicMessages, details)).is_err());
    // Reasoning without a state is text, which any wire may send.
    let thought = Assistant {
        reasoning: Some("t".into()),
        ..Assistant::text("answer".into())
    };
    assert!(super::check(&thought).is_ok());
}

#[test]
fn a_seal_stays_with_its_wire_and_model() {
    let sealed = |wire: Wire, output: Value, reasoning: &str| {
        let user = Message::user("hi".into());
        let first = send_a(wire, std::slice::from_ref(&user));
        let mut reply = sealed_reply(wire, output);
        reply.reasoning = Some(reasoning.into());
        record(&mut reply, &first);
        vec![user, reply.into()]
    };
    let send = |wire, model, messages: &[Message]| send(wire, "https://a", model, messages);
    // Chat's details go back only to the model that wrote them. Another
    // model on the same endpoint gets the reasoning text.
    let details = json!({"type":"reasoning.text","text":"t","signature":"s"});
    let chat = sealed(Wire::ChatCompletions, json!([details]), "t");
    let body = send(Wire::ChatCompletions, "m", &chat).body;
    assert_eq!(body["messages"][1]["reasoning_details"], json!([details]));
    let other = send(Wire::ChatCompletions, "n", &chat);
    assert_eq!(other.body["messages"][1]["reasoning"], "t");
    assert_eq!(other.body["messages"][1].get("reasoning_details"), None);
    assert_eq!(other.unsent, 0);
    // Google's shim takes no reasoning text back, so there it is unsent.
    let gemini = Target {
        dialect: Dialect::Gemini,
        ..target("https://a", "n")
    };
    let sent = send_with(Wire::ChatCompletions, &gemini, &chat, &Urls::default());
    assert_eq!(sent.unsent, 1);
    // Details with no reasoning text do not go to another model, so the
    // reply counts as unsent there.
    let mut textless = chat.clone();
    reply_at(&mut textless, 1).reasoning = None;
    assert_eq!(send(Wire::ChatCompletions, "n", &textless).unsent, 1);
    // Responses' seal goes to Responses only: Chat gets the reasoning
    // text, and Claude gets neither the seal nor the text.
    let responses = sealed(
        Wire::OpenaiResponses,
        json!([
            {"type":"reasoning","id":"r","summary":[{"type":"summary_text","text":"thinking"}],"encrypted_content":"opaque-synthetic-reasoning"},
            {"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"answer"}]},
        ]),
        "thinking",
    );
    let body = |wire| send(wire, "m", &responses).body;
    assert_eq!(
        body(Wire::ChatCompletions)["messages"][1]["reasoning"],
        "thinking"
    );
    for (wire, sealed) in Wire::ALL.into_iter().zip([false, true, false, false]) {
        let sent = body(wire)
            .to_string()
            .contains("opaque-synthetic-reasoning");
        assert_eq!(sent, sealed, "{wire:?}");
    }
    // Claude's seal goes to Claude only: Responses gets neither the
    // signature nor the thinking block.
    let claude = sealed(
        Wire::AnthropicMessages,
        json!([
            {"type":"thinking","thinking":"thought-synthetic","signature":"sig-synthetic"},
            {"type":"text","text":"answer"},
        ]),
        "thought-synthetic",
    );
    let sent = send(Wire::OpenaiResponses, "m", &claude);
    assert!(!sent.body.to_string().contains("sig-synthetic"));
    assert!(!sent.body.to_string().contains("thought-synthetic"));
    assert_eq!(sent.unsent, 1);
    let body = send(Wire::AnthropicMessages, "m", &claude).body;
    assert!(body.to_string().contains("sig-synthetic"));
    // Gemini's call `extra_content` rides in `provider_state` and stays with
    // the endpoint, wire, and model that wrote it.
    let user = Message::user("hi".into());
    let first = send(Wire::ChatCompletions, "m", std::slice::from_ref(&user));
    let sig = json!({"google":{"thought_signature":"gemini-sig"}});
    let mut call_reply = sealed_reply(
        Wire::ChatCompletions,
        json!([{"type":"tool_call","id":"c1","extra_content":sig}]),
    );
    call_reply.tool_calls = vec![Call::shell("c1".into(), "{}".into())];
    record(&mut call_reply, &first);
    let result = Message::tool("c1".into(), ToolResult::exited(0), "ok".into());
    let gemini = vec![user, call_reply.into(), result];
    let same = send(Wire::ChatCompletions, "m", &gemini);
    assert_eq!(same.body["messages"][1]["tool_calls"][0]["extra_content"], sig);
    assert_eq!(same.unsent, 0);
    for (label, sent) in [
        ("other model", send(Wire::ChatCompletions, "other", &gemini)),
        (
            "other endpoint",
            super::request(
                Wire::ChatCompletions,
                &target("https://b", "m"),
                Vec::new(),
                &gemini,
                &Urls::default(),
                lh_testkit::sha256,
            )
            .unwrap(),
        ),
        ("responses", send(Wire::OpenaiResponses, "m", &gemini)),
        ("anthropic", send(Wire::AnthropicMessages, "m", &gemini)),
    ] {
        assert!(!sent.body.to_string().contains("gemini-sig"), "{label}");
        assert_eq!(sent.unsent, 1, "{label}");
    }
}

#[test]
fn interleaved_claude_thinking_goes_back_verbatim() {
    let mut history = opening();
    let first = send_a(Wire::AnthropicMessages, &history);
    // A Claude reply whose thinking comes before its text and after it.
    let mut reply = sealed_reply(
        Wire::AnthropicMessages,
        json!([
            {"type":"thinking","thinking":"A","signature":"sa"},
            {"type":"text","text":"answer"},
            {"type":"thinking","thinking":"B","signature":"sb"},
        ]),
    );
    reply.reasoning = Some("A\n\nB".into());
    record(&mut reply, &first);
    let output = reply.provider_state.as_ref().unwrap().output.clone();
    history.push(reply.into());
    history.push(Message::user("more".into()));
    // Unedited, the whole reply goes back, thinking on both sides of its text.
    let sent = send_a(Wire::AnthropicMessages, &history);
    assert_eq!(sent.body["messages"][1]["content"], json!(output));
    assert_eq!(sent.unsent, 0);
}
#[test]
fn a_seal_that_no_longer_matches_its_reply_is_left_out() {
    let mut history = opening();
    let first = send_a(Wire::AnthropicMessages, &history);
    let mut reply = sealed_reply(
        Wire::AnthropicMessages,
        json!([
            {"type":"thinking","thinking":"A","signature":"sa"},
            {"type":"tool_use","id":"c1","name":"shell","input":{"command":"ls"}},
        ]),
    );
    reply.content = None;
    reply.tool_calls = vec![Call::shell("c1".into(), r#"{"command":"ls"}"#.into())];
    reply.reasoning = Some("A".into());
    record(&mut reply, &first);
    history.push(reply.into());
    let result = ToolResult::exited(0);
    history.push(Message::tool("c1".into(), result, "out".into()));
    // The text changed without an edit, so the seal no longer matches the
    // reply. The reply goes as its text and calls, with no thinking: no error.
    reply_at(&mut history, 2).content = Some("changed".into());
    let sent = send_a(Wire::AnthropicMessages, &history);
    let content = &sent.body["messages"][1]["content"];
    assert_eq!(content[0], json!({"type":"text","text":"changed"}));
    assert_eq!(content[1]["type"], "tool_use");
    assert_eq!(len(content), 2);
    assert_eq!(sent.unsent, 1);
}
#[test]
fn responses_reasoning_text_stands_for_reasoning_without_a_summary() {
    let reasoning = json!({"id":"rs","type":"reasoning","summary":[],
            "content":[{"type":"reasoning_text","text":"why not"}]});
    let answer = json!({"id":"msg","type":"message","role":"assistant",
            "content":[{"type":"output_text","text":"answer"}],"status":"completed"});
    let stream = lh_testkit::events(&[
        json!({"type":"response.created","response":{"id":"resp"}}),
        json!({"type":"response.output_item.added","output_index":0,
                "item":{"id":"rs","type":"reasoning","summary":[],"content":[]}}),
        json!({"type":"response.reasoning_text.delta","item_id":"rs",
                "output_index":0,"content_index":0,"delta":"why not"}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.output_item.added","output_index":1,
                "item":{"id":"msg","type":"message","role":"assistant","content":[]}}),
        json!({"type":"response.output_text.delta","item_id":"msg",
                "output_index":1,"content_index":0,"delta":"answer"}),
        json!({"type":"response.output_item.done","output_index":1,"item":answer}),
        json!({"type":"response.completed",
                "response":{"id":"resp","status":"completed","output":[reasoning,answer]}}),
    ]);
    let mut message = decoded(Wire::OpenaiResponses, stream.as_bytes());
    assert_eq!(message.reasoning.as_deref(), Some("why not"));
    let mut history = opening();
    let first = send_a(Wire::OpenaiResponses, &history);
    record(&mut message, &first);
    history.push(message.into());
    history.push(Message::user("more".into()));
    // Unchanged, the reasoning item goes back as it came.
    let sent = send_a(Wire::OpenaiResponses, &history);
    assert_eq!(sent.body["input"][1], reasoning);
    assert_eq!(sent.unsent, 0);
    // Chat takes no seal, so the reasoning goes as its text.
    let sent = send_a(Wire::ChatCompletions, &history);
    assert_eq!(sent.body["messages"][2]["reasoning"], "why not");
    assert_eq!(sent.body["messages"][2]["content"], "answer");
    assert_eq!(sent.unsent, 0);
}

/// What a random reply holds, streamed in pieces.
#[derive(Default)]
struct Reply {
    text: Vec<String>,
    reasoning: Vec<String>,
    /// Reasoning the provider hid: no text, only its own copy of it.
    hidden: bool,
    calls: Vec<(String, Vec<String>)>,
}
/// Text with the characters JSON and SSE treat apart.
fn text(rng: &mut Rng) -> String {
    let parts = ["a", " ", "\n", "\r\n\r\n", "\"", "\\", "é", "🙂", "data: x"];
    (0..rng.range(1..=6)).map(|_| *rng.pick(&parts)).collect()
}
fn pieces(rng: &mut Rng, text: &str) -> Vec<String> {
    let mut pieces = vec![String::new()];
    for c in text.chars() {
        if rng.chance(30) {
            pieces.push(String::new());
        }
        pieces.last_mut().unwrap().push(c);
    }
    pieces.retain(|piece| !piece.is_empty());
    pieces
}
fn reply(rng: &mut Rng) -> Reply {
    let mut reply = Reply::default();
    if rng.chance(50) {
        let reasoning = text(rng);
        reply.reasoning = pieces(rng, &reasoning);
    }
    reply.hidden = reply.reasoning.is_empty() && rng.chance(50);
    for index in 0..rng.below(3) {
        let arguments = json!({"command": text(rng)}).to_string();
        let call = (format!("call_{index}"), pieces(rng, &arguments));
        reply.calls.push(call);
    }
    if reply.calls.is_empty() || rng.chance(50) {
        let mut text = text(rng);
        // Blank text alone is an empty reply.
        if reply.calls.is_empty() && text.trim().is_empty() {
            text.push('a');
        }
        reply.text = pieces(rng, &text);
    }
    reply
}
/// `values` as SSE events, with random line ends and comments.
fn sse(rng: &mut Rng, values: &[Value]) -> Vec<u8> {
    let mut stream = Vec::new();
    for value in values {
        let end = *rng.pick(&["\n", "\r\n"]);
        if rng.chance(10) {
            stream.extend(format!(": keep-alive{end}").as_bytes());
        }
        // Claude names each event after its type.
        if let Some(name) = value["type"].as_str().filter(|_| rng.chance(80)) {
            stream.extend(format!("event: {name}{end}").as_bytes());
        }
        let value = match value {
            Value::String(marker) => marker.clone(),
            value => value.to_string(),
        };
        stream.extend(format!("data: {value}{end}{end}").as_bytes());
    }
    stream
}
/// `reply` as a random stream of `wire`.
fn stream(wire: Wire, rng: &mut Rng, reply: &Reply) -> Vec<u8> {
    match wire {
        Wire::ChatCompletions => chat(rng, reply),
        Wire::OpenaiResponses => responses(rng, reply),
        Wire::AnthropicMessages => anthropic(rng, reply),
        Wire::GeminiInteractions => gemini_stream(rng, reply),
    }
}
fn chat(rng: &mut Rng, reply: &Reply) -> Vec<u8> {
    let delta = |delta: Value| json!({"choices":[{"index":0,"delta":delta}]});
    let mut values: Vec<_> = (reply.reasoning.iter())
        .map(|piece| delta(json!({"reasoning_content": piece})))
        .collect();
    if reply.hidden {
        let details = json!([{"type":"reasoning.encrypted","data":"opaque"}]);
        values.push(delta(json!({"reasoning_details": details})));
    }
    values.extend(
        reply
            .text
            .iter()
            .map(|piece| delta(json!({"content": piece}))),
    );
    for (index, (id, arguments)) in reply.calls.iter().enumerate() {
        for (n, piece) in arguments.iter().enumerate() {
            let call = match n {
                0 => {
                    json!({"index":index,"id":id,"type":"function","function":{"name":"shell","arguments":piece}})
                }
                _ => json!({"index":index,"function":{"arguments":piece}}),
            };
            values.push(delta(json!({"tool_calls":[call]})));
        }
    }
    let reason = if reply.calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    values.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]}));
    if rng.chance(50) {
        values.push(json!({"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2}}));
    }
    values.push("[DONE]".into());
    sse(rng, &values)
}
fn responses(rng: &mut Rng, reply: &Reply) -> Vec<u8> {
    let mut values = vec![json!({"type":"response.created","response":{"id":"resp"}})];
    let mut items = Vec::new();
    let mut item = |values: &mut Vec<Value>, start: Value, deltas: Vec<Value>, done: Value| {
        let index = items.len();
        values.push(json!({"type":"response.output_item.added","output_index":index,"item":start}));
        for mut delta in deltas {
            delta["output_index"] = index.into();
            values.push(delta);
        }
        values.push(json!({"type":"response.output_item.done","output_index":index,"item":done}));
        items.push(done);
    };
    if !reply.reasoning.is_empty() || reply.hidden {
        let deltas = (reply.reasoning.iter())
                .map(|piece| json!({"type":"response.reasoning_summary_text.delta","item_id":"rs","summary_index":0,"delta":piece}))
                .collect();
        let summary: Vec<_> = (!reply.reasoning.is_empty())
            .then(|| json!({"type":"summary_text","text":reply.reasoning.concat()}))
            .into_iter()
            .collect();
        item(
            &mut values,
            json!({"id":"rs","type":"reasoning","summary":[]}),
            deltas,
            json!({"id":"rs","type":"reasoning","summary":summary,"encrypted_content":"opaque"}),
        );
    }
    if !reply.text.is_empty() {
        let deltas = (reply.text.iter())
                .map(|piece| json!({"type":"response.output_text.delta","item_id":"msg","content_index":0,"delta":piece}))
                .collect();
        let content = [json!({"type":"output_text","text":reply.text.concat()})];
        item(
            &mut values,
            json!({"id":"msg","type":"message","role":"assistant","content":[],"status":"in_progress"}),
            deltas,
            json!({"id":"msg","type":"message","role":"assistant","content":content,"status":"completed"}),
        );
    }
    for (id, arguments) in &reply.calls {
        let item_id = format!("fc_{id}");
        let deltas = (arguments.iter())
                .map(|piece| json!({"type":"response.function_call_arguments.delta","item_id":item_id,"delta":piece}))
                .collect();
        let call = |arguments: String| json!({"id":item_id,"type":"function_call","call_id":id,"name":"shell","arguments":arguments,"status":"completed"});
        item(
            &mut values,
            call(String::new()),
            deltas,
            call(arguments.concat()),
        );
    }
    let mut response = json!({"id":"resp","status":"completed","output":items});
    if rng.chance(50) {
        response["usage"] = json!({"input_tokens":3,"output_tokens":2,"total_tokens":5});
    }
    values.push(json!({"type":"response.completed","response":response}));
    sse(rng, &values)
}
fn anthropic(rng: &mut Rng, reply: &Reply) -> Vec<u8> {
    let usage = json!({"input_tokens":3,"output_tokens":1});
    let mut values = vec![
        json!({"type":"message_start","message":{"id":"msg","type":"message",
            "role":"assistant","content":[],"stop_reason":null,"usage":usage}}),
    ];
    let mut index = 0;
    let mut block = |values: &mut Vec<Value>, start: Value, deltas: Vec<Value>| {
        values.push(json!({"type":"content_block_start","index":index,"content_block":start}));
        for delta in deltas {
            if rng.chance(10) {
                values.push(json!({"type":"ping"}));
            }
            values.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
        }
        values.push(json!({"type":"content_block_stop","index":index}));
        index += 1;
    };
    if !reply.reasoning.is_empty() {
        let mut deltas: Vec<_> = (reply.reasoning.iter())
            .map(|piece| json!({"type":"thinking_delta","thinking":piece}))
            .collect();
        deltas.push(json!({"type":"signature_delta","signature":"c2ln"}));
        let start = json!({"type":"thinking","thinking":"","signature":""});
        block(&mut values, start, deltas);
    }
    if reply.hidden {
        let start = json!({"type":"redacted_thinking","data":"opaque"});
        block(&mut values, start, Vec::new());
    }
    if !reply.text.is_empty() {
        let deltas = reply
            .text
            .iter()
            .map(|piece| json!({"type":"text_delta","text":piece}))
            .collect();
        block(&mut values, json!({"type":"text","text":""}), deltas);
    }
    for (id, arguments) in &reply.calls {
        let deltas = (arguments.iter())
            .map(|piece| json!({"type":"input_json_delta","partial_json":piece}))
            .collect();
        let start = json!({"type":"tool_use","id":id,"name":"shell","input":{}});
        block(&mut values, start, deltas);
    }
    let reason = if reply.calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    values.push(
        json!({"type":"message_delta","delta":{"stop_reason":reason},
            "usage":{"output_tokens":2}}),
    );
    values.push(json!({"type":"message_stop"}));
    sse(rng, &values)
}

/// Decodes `stream` in random pieces, checking after every event that
/// the text shown only grows: the screen prints it as it comes.
fn read<D: Decode + Default>(rng: &mut Rng, stream: &[u8]) -> (D, Result<()>) {
    let width = *rng.pick(&[1, 5, 64, 8192]);
    let input = BufReader::with_capacity(width, Pieces::new(stream, rng));
    let mut decoder = D::default();
    let mut last = (String::new(), String::new(), (0, 0));
    let result = decode(&mut decoder, input, &mut |decoder: &D, _| {
        let (text, reasoning) = decoder.shown();
        let streamed = decoder.streamed();
        assert!(text.starts_with(&last.0) && reasoning.starts_with(&last.1));
        assert!(streamed.0 >= last.2.0 && streamed.1 >= last.2.1);
        last = (text.into(), reasoning.into(), streamed);
        Ok(())
    });
    (decoder, result)
}
fn check<D: Decode + Default>(rng: &mut Rng, reply: &Reply, stream: &[u8]) {
    let (decoder, result) = read::<D>(rng, stream);
    result.unwrap();
    let message = decoder.result().unwrap().message;
    assert_eq!(
        message.content.as_deref().unwrap_or(""),
        reply.text.concat()
    );
    let calls: Vec<_> = (message.tool_calls.iter())
        .map(|call| (call.id.clone(), call.function.arguments.clone()))
        .collect();
    let expected: Vec<_> = (reply.calls.iter())
        .map(|(id, arguments)| (id.clone(), arguments.concat()))
        .collect();
    assert_eq!(calls, expected);
    assert_eq!(decoder.shown().1, reply.reasoning.concat());
    let whole = format!("{:?}", decoder.result());
    // Cut short, the reply is whole or a failure, never another reply.
    let cut = rng.below(stream.len());
    let (decoder, result) = read::<D>(rng, &stream[..cut]);
    if result.is_ok()
        && let Ok(reply) = decoder.result()
    {
        assert_eq!(format!("{:?}", Ok::<_, Error>(reply)), whole);
    }
    // Damaged, it fails by name or decodes; it never panics.
    let damaged = rng.mutate(stream);
    let (decoder, result) = read::<D>(rng, &damaged);
    if result.is_ok() {
        let _ = decoder.result();
    }
}

/// `stream`'s reply, as the decoder of `wire` reads it.
fn decoded(wire: Wire, stream: &[u8]) -> Assistant {
    fn read<D: Decode + Default>(stream: &[u8]) -> Assistant {
        let mut decoder = D::default();
        feed(&mut decoder, stream, 64).unwrap();
        decoder.result().unwrap().message
    }
    match wire {
        Wire::ChatCompletions => read::<chat::Decoder>(stream),
        Wire::OpenaiResponses => read::<responses::Decoder>(stream),
        Wire::AnthropicMessages => read::<anthropic::Decoder>(stream),
        Wire::GeminiInteractions => read::<gemini::Decoder>(stream),
    }
}
/// `reply` decoded from a random stream of `wire`, and recorded after the
/// opening it answers, with a result for each of its calls; and that
/// opening's request.
fn answered(wire: Wire, rng: &mut Rng, reply: &Reply) -> (Vec<Message>, Request) {
    let stream = stream(wire, rng, reply);
    let mut history = opening();
    let first = send_a(wire, &history);
    let mut message = decoded(wire, &stream);
    if message.provider_state.is_some() {
        record(&mut message, &first);
    }
    history.push(message.into());
    for (id, _) in &reply.calls {
        let result = ToolResult::exited(0);
        history.push(Message::tool(id.clone(), result, "out".into()));
    }
    (history, first)
}

fn gemini_stream(rng: &mut Rng, reply: &Reply) -> Vec<u8> {
    let mut values = vec![json!({
        "event_type": "interaction.created",
        "interaction": {"object": "interaction", "model": "gemini-4-neon"}
    })];
    let mut index = 0usize;
    if !reply.reasoning.is_empty() || reply.hidden {
        values.push(json!({"event_type": "step.start", "index": index, "step": {"type": "thought"}}));
        for piece in &reply.reasoning {
            values.push(json!({
                "event_type": "step.delta",
                "index": index,
                "delta": {"type": "thought_summary", "content": {"type": "text", "text": piece}}
            }));
        }
        values.push(json!({
            "event_type": "step.delta",
            "index": index,
            "delta": {"type": "thought_signature", "signature": "sig-opaque"}
        }));
        values.push(json!({"event_type": "step.stop", "index": index}));
        index += 1;
    }
    if !reply.text.is_empty() {
        values.push(json!({"event_type": "step.start", "index": index, "step": {"type": "model_output"}}));
        for piece in &reply.text {
            values.push(json!({
                "event_type": "step.delta",
                "index": index,
                "delta": {"type": "text", "text": piece}
            }));
        }
        values.push(json!({"event_type": "step.stop", "index": index}));
        index += 1;
    }
    for (id, arguments) in &reply.calls {
        values.push(json!({
            "event_type": "step.start",
            "index": index,
            "step": {"type": "function_call", "id": id, "name": "shell", "arguments": {}}
        }));
        for piece in arguments {
            values.push(json!({
                "event_type": "step.delta",
                "index": index,
                "delta": {"type": "arguments_delta", "arguments": piece}
            }));
        }
        values.push(json!({"event_type": "step.stop", "index": index}));
        index += 1;
    }
    let status = if reply.calls.is_empty() {
        "completed"
    } else {
        "requires_action"
    };
    values.push(json!({
        "event_type": "interaction.completed",
        "interaction": {"status": status}
    }));
    let mut out = sse(rng, &values);
    out.extend_from_slice(b"event: done
data: [DONE]

");
    out
}
