use super::*;
use crate::conversation::{Status, ToolResult};
use crate::feed;
/// A test request, which sends reasoning as most backends read it.
fn request(to: &Target, tools: Vec<Value>, messages: &[Message]) -> Result<Request> {
    super::request(
        to,
        tools,
        messages,
        &mut Urls::default(),
        lh_testkit::sha256,
    )
}
fn send(messages: &[Message]) -> Request {
    request(&model(), tool(), messages).unwrap()
}
fn model() -> Target<'static> {
    Target {
        model: "m",
        ..Target::default()
    }
}
fn body(messages: &[Message]) -> Value {
    send(messages).body
}
fn shell(timeout: u32) -> Vec<Value> {
    let prompt = include_str!("../../../config/src/prompts/shell.md");
    vec![conversation::shell_schema(
        "shell",
        prompt,
        timeout,
        86_400,
        &[],
        "",
        lh_core::argv::InputMode::Arg,
    )]
}
fn tool() -> Vec<Value> {
    shell(60)
}
fn result(id: &str, text: &str) -> Message {
    Message::tool(id.into(), ToolResult::new(Status::Exited), text.into())
}
fn after(before: &[Message], mut reply: Message) -> Message {
    if let Some(state) = &mut reply.provider_state {
        state.prefix = send(before).prefix;
    }
    reply
}
fn fed(stream: &str) -> Decoder {
    let mut decoder = Decoder::default();
    feed(&mut decoder, stream.as_bytes(), 64).unwrap();
    decoder
}
fn decode(stream: &str) -> Result<ModelResult> {
    let mut decoder = Decoder::default();
    feed(&mut decoder, stream.as_bytes(), 64)?;
    decoder.result()
}
fn stream(events: &[Value]) -> String {
    lh_testkit::events(events) + "data: [DONE]\n\n"
}
#[test]
fn reasoning_effort_is_encoded_and_default_is_omitted() {
    let message = [Message::text(Role::User, "hi".into())];
    let body = |max_tokens, effort| {
        let to = Target {
            max_tokens,
            effort: Some(effort),
            ..model()
        };
        request(&to, tool(), &message).unwrap().body
    };
    assert_eq!(body(Some(16), Effort::Low)["reasoning_effort"], "low");
    assert_eq!(body(Some(16), Effort::Disabled)["reasoning_effort"], "none");
    let body = body(None, Effort::Default);
    assert!(body.get("reasoning_effort").is_none());
    // No limit is sent unless the profile sets one.
    assert!(body.get("max_tokens").is_none());

    // Google takes the level in `thinking_config`, and thought summaries with it.
    let gemini = |effort| {
        let to = Target {
            effort,
            reasoning: Reasoning::Gemini,
            ..model()
        };
        request(&to, tool(), &message).unwrap().body
    };
    let config = |effort| gemini(effort)["extra_body"]["google"]["thinking_config"].clone();
    let thoughts = json!({"include_thoughts": true});
    assert_eq!(config(None), thoughts);
    assert_eq!(config(Some(Effort::Default)), thoughts);
    let high = json!({"include_thoughts": true, "thinking_level": "high"});
    assert_eq!(config(Some(Effort::High)), high);
    assert!(gemini(Some(Effort::High)).get("reasoning_effort").is_none());
    let off = gemini(Some(Effort::Disabled));
    assert_eq!(off["reasoning_effort"], "none");
    assert!(off.get("extra_body").is_none());
}
#[test]
fn a_leading_thought_block_is_reasoning_on_gemini_however_it_is_split() {
    let call = json!({"tool_calls":[{"id":"c","type":"function","function":{"name":"shell","arguments":"{\"command\":\"ls\"}"}}]});
    let text = |chunks: &[&str]| -> Vec<Value> {
        chunks.iter().map(|text| json!({"content": text})).collect()
    };
    let (gemini, other) = (Reasoning::Gemini, Reasoning::Text);
    for (backend, mut deltas, called, content, reasoning) in [
        (
            gemini,
            text(&["<thought>a", "b</thought>0"]),
            false,
            "0",
            "ab",
        ),
        (
            gemini,
            text(&["<tho", "ught>a</th", "ought>", "ans"]),
            false,
            "ans",
            "a",
        ),
        (
            gemini,
            text(&["", "<thought>", "a<", "/thought>b"]),
            false,
            "b",
            "a",
        ),
        (gemini, text(&["<thought>a</thought>"]), true, "", "a"),
        (gemini, text(&["<thought>a</"]), true, "", "a</"),
        (gemini, text(&["<tho"]), false, "<tho", ""),
        (gemini, text(&["<", "b"]), false, "<b", ""),
        (
            gemini,
            text(&["plain <thought>x</thought>"]),
            false,
            "plain <thought>x</thought>",
            "",
        ),
        (
            gemini,
            vec![json!({"reasoning": "r", "content": "<thought>t</thought>a"})],
            false,
            "a",
            "rt",
        ),
        (other, text(&["<thought>x"]), false, "<thought>x", ""),
    ] {
        deltas.extend(called.then(|| call.clone()));
        let mut events: Vec<_> = (deltas.iter())
            .map(|delta| json!({"choices":[{"index":0,"delta":delta}]}))
            .collect();
        events.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
        let mut decoder = Decoder::new(backend);
        feed(&mut decoder, stream(&events).as_bytes(), 64).unwrap();
        assert!(decoder.pending.len() < CLOSE.len());
        let message = decoder.result().unwrap().message;
        assert_eq!(message.content.as_deref(), Some(content), "{deltas:?}");
        assert_eq!(
            message.reasoning.as_deref().unwrap_or(""),
            reasoning,
            "{deltas:?}"
        );
        assert_eq!(message.tool_calls.len(), usize::from(called));
    }
}
#[test]
fn files_follow_their_batch_of_calls_in_a_user_message() {
    let file = |sha: char| Media {
        kind: crate::media::Kind::Png,
        bytes: 10,
        width: 1,
        height: 1,
        sha256: sha.to_string().repeat(64),
        name: None,
    };
    let body = |messages: &[Message]| {
        let mut urls = Urls::default();
        urls.insert(file('a').sha256, "data:a".into());
        urls.insert(file('b').sha256, "data:b".into());
        let request = super::request(&model(), tool(), messages, &mut urls, lh_testkit::sha256);
        request.unwrap().body
    };
    let mut user = Message::text(Role::User, "see".into());
    user.files = vec![Media {
        name: Some("x.png".into()),
        ..file('a')
    }];
    let mut calls = Message::text(Role::Assistant, String::new());
    let call = |id: &str| Call::shell(id.into(), "{}".into());
    calls.tool_calls = vec![call("c1"), call("c2")];
    let mut viewed = result("c1", "exit 0");
    viewed.files = vec![file('b')];
    let messages = [user, calls, viewed, result("c2", "exit 0")];
    let body0 = body(&messages);
    let wired = body0["messages"].as_array().unwrap();
    let text = |text: &str| json!({"type":"text","text":text});
    let image = |url: &str| json!({"type":"image_url","image_url":{"url":url}});
    let content = [
        text("see"),
        text("x.png, image/png 1x1, 10 bytes"),
        image("data:a"),
    ];
    assert_eq!(wired[0]["content"], json!(content));
    assert_eq!((wired.len(), &wired[2]["content"]), (5, &json!("exit 0")));
    assert_eq!(wired[3]["role"], "tool");
    let content = [text("call c1: image/png 1x1, 10 bytes"), image("data:b")];
    assert_eq!(wired[4], json!({"role":"user","content":content}));
    // A later reply leaves the bytes before it as they were.
    let more = [
        &messages[..],
        &[Message::text(Role::Assistant, "done".into())],
    ]
    .concat();
    assert_eq!(body(&more)["messages"].as_array().unwrap()[..5], wired[..]);
    // A document goes as a file, named after its stored file.
    let mut documents = messages.to_vec();
    let pdf = Media {
        kind: crate::media::Kind::Pdf,
        width: 0,
        height: 0,
        ..file('b')
    };
    documents[2].files = vec![pdf];
    let filename = format!("{}.pdf", "b".repeat(64));
    let content = json!([
        text("call c1: application/pdf, 10 bytes"),
        {"type":"file","file":{"filename":filename,"file_data":"data:b"}}
    ]);
    assert_eq!(body(&documents)["messages"][4]["content"], content);
}
#[test]
fn usage_cache_details_and_repeated_accounting_frames_are_kept() {
    let stream = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"total_tokens\":110,\"prompt_tokens_details\":{\"cached_tokens\":40,\"cache_write_tokens\":20}}}\n\n",
        "data: [DONE]\n\n",
    );
    let usage = decode(stream).unwrap().usage.unwrap();
    assert_eq!(
        (usage.cached_tokens, usage.cache_write_tokens),
        (Some(40), Some(20))
    );
    // OpenRouter ends with a frame of usage after the one that ends the reply.
    let stream = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\",\"role\":\"assistant\"},\"finish_reason\":\"stop\",\"native_finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1,\"total_tokens\":6,\"cost\":0.1}}\n\n",
        "data: [DONE]\n\n",
    );
    let result = decode(stream).unwrap();
    assert_eq!(result.message.content.as_deref(), Some("hello"));
    assert_eq!(result.usage.unwrap().prompt_tokens, 5);
    // OpenCode Go repeats the accounting frame.
    let stream = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"online\",\"reasoning_content\":\"\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\",\"role\":\"assistant\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":36,\"completion_tokens\":30,\"total_tokens\":66,\"completion_tokens_details\":{\"reasoning_tokens\":26}}}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":36,\"completion_tokens\":30,\"total_tokens\":66,\"completion_tokens_details\":{\"reasoning_tokens\":26}}}\n\n",
        "data: [DONE]\n\n",
    );
    let result = decode(stream).unwrap();
    assert_eq!(result.message.content.as_deref(), Some("online"));
    let usage = result.usage.unwrap();
    assert_eq!(
        (usage.prompt_tokens, usage.reasoning_tokens),
        (36, Some(26))
    );
    // OpenCode Go reports the cache breakdown only on the trailing frame,
    // after the frame that ends the reply carried the bare counts: a
    // repeat that only adds detail is kept, and a changed one is a fault.
    let repeat = |prompt: u64, details: Value| {
        let end = json!({"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":2}});
        let repeat = json!({"choices":[],"usage":{"prompt_tokens":prompt,"completion_tokens":2,
                "prompt_tokens_details":details}});
        decode(&self::stream(&[end, repeat]))
    };
    let usage = repeat(10, json!({"cached_tokens":8}))
        .unwrap()
        .usage
        .unwrap();
    assert_eq!((usage.prompt_tokens, usage.cached_tokens), (10, Some(8)));
    // A repeat may grow a count, as a running total does, and may not shrink one.
    assert_eq!(
        repeat(12, json!({})).unwrap().usage.unwrap().prompt_tokens,
        12
    );
    assert_eq!(repeat(9, json!({})).unwrap_err().name(), "InvalidStream");
}
#[test]
fn a_running_usage_total_on_every_chunk_keeps_the_last_count() {
    // Gemini repeats its usage on each chunk; both completion and prompt counts
    // may grow as the reply streams (including on the terminal frame).
    let chunks = [
        json!({"choices":[{"index":0,"delta":{"content":"It is sunny","role":"assistant"}}],
            "usage":{"prompt_tokens":150,"completion_tokens":13,"total_tokens":226}}),
        json!({"choices":[{"index":0,"delta":{"content":" in Paris.","role":"assistant"}}],
            "usage":{"prompt_tokens":150,"completion_tokens":21,"total_tokens":234}}),
        json!({"choices":[{"index":0,"delta":{"role":"assistant",
            "extra_content":{"google":{"thought_signature":"sig"}}},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":192,"completion_tokens":21,"total_tokens":276}}),
    ];
    let result = decode(&stream(&chunks)).unwrap();
    assert_eq!(
        result.message.content.as_deref(),
        Some("It is sunny in Paris.")
    );
    let usage = result.usage.unwrap();
    assert_eq!(
        (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.reasoning_tokens
        ),
        (192, 84, Some(63))
    );
    // A running total that shrinks between frames is still a fault.
    let end = json!({"choices":[{"index":0,"delta":{"content":"OK"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":41,"completion_tokens":2}});
    let shrunk = json!({"choices":[],"usage":{"prompt_tokens":41,"completion_tokens":1}});
    assert_eq!(
        decode(&stream(&[end, shrunk])).unwrap_err().name(),
        "InvalidStream"
    );
}
#[test]
fn gemini_thinking_shown_only_in_the_total_is_billed_as_output() {
    // Gemini's streamed usage for a one-word answer: 1,699 thinking tokens are in
    // `total_tokens` alone, and each frame's count grows with its total.
    let chunks = [
        json!({"choices":[{"index":0,"delta":{"content":"Yes.","role":"assistant"}}],
            "usage":{"prompt_tokens":59,"completion_tokens":2,"total_tokens":1760}}),
        json!({"choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":59,"completion_tokens":3,"total_tokens":1761}}),
    ];
    let usage = decode(&stream(&chunks)).unwrap().usage.unwrap();
    assert_eq!(
        (
            usage.prompt_tokens,
            usage.completion_tokens,
            usage.reasoning_tokens
        ),
        (59, 1702, Some(1699))
    );
}
#[test]
fn a_partial_usage_object_leaves_the_counts_unknown_not_the_reply_failed() {
    // A frame that reports half its accounting is not a failed reply.
    let stream = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"completion_tokens\":1}}\n\n",
        "data: [DONE]\n\n",
    );
    let result = decode(stream).unwrap();
    assert_eq!(result.message.content.as_deref(), Some("hi"));
    assert!(result.usage.is_none());

    // A usage that parsed is kept rather than replaced by a partial one.
    let stream = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n",
        "data: {\"choices\":[],\"usage\":{\"completion_tokens\":3}}\n\n",
        "data: [DONE]\n\n",
    );
    let usage = decode(stream).unwrap().usage.unwrap();
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (10, 2));
}
#[test]
fn terminal_and_every_split() {
    let stream=b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    for width in 1..=stream.len() {
        let mut d = Decoder::default();
        feed(&mut d, stream, width).unwrap();
        assert_eq!(
            d.result().unwrap().message.content.as_deref(),
            Some("hello")
        );
    }
    let trailing = [&stream[..], b"oops"].concat();
    assert!(feed(&mut Decoder::default(), &trailing, 64).is_err());
    let mut d = Decoder::default();
    feed(&mut d, &stream[..stream.len() - 14], 64).unwrap();
    assert!(d.result().is_err());
}
#[test]
fn gemini_calls_without_an_index_are_whole_calls() {
    // Gemini sends each call whole, without an index, signs the first of a
    // parallel batch via `extra_content`, and ends the reply with `stop`.
    let call = |id: &str, name: &str, arguments: &str| json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments}});
    let chunk = |calls: Value| json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":calls}}]});
    let stop = json!({"choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":"stop"}]});
    let extra = json!({"google":{"thought_signature":"c2ln"}});
    let mut signed = call("a", "shell", r#"{"command":"pwd"}"#);
    signed["extra_content"] = extra.clone();
    let whole = stream(&[
        chunk(json!([signed])),
        chunk(json!([call("b", "shell", "{}")])),
        stop.clone(),
    ]);
    let decoded = decode(&whole).unwrap();
    let got: Vec<_> = (decoded.message.tool_calls.iter())
        .map(|c| (c.id.as_str(), c.function.arguments.as_str()))
        .collect();
    assert_eq!(got, [("a", r#"{"command":"pwd"}"#), ("b", "{}")]);

    // The thought signature rides in `provider_state` and replays only on the
    // signed call after the prefix it came after, without emitting empty
    // `reasoning_details`.
    let before = [Message::text(Role::User, "go".into())];
    let reply = after(&before, decoded.message);
    let history = [
        before[0].clone(),
        reply.clone(),
        self::result("a", "ok"),
        self::result("b", "ok"),
    ];
    let sent = send(&history);
    assert_eq!(sent.unsent, 0);
    let assistant = &sent.body["messages"][1];
    assert!(assistant.get("reasoning_details").is_none());
    assert_eq!(assistant["tool_calls"][0]["extra_content"], extra);
    assert!(assistant["tool_calls"][1].get("extra_content").is_none());

    // After a changed prefix, the signed call data is dropped and counted unsent.
    let edited = [
        Message::text(Role::User, "changed".into()),
        reply,
        self::result("a", "ok"),
        self::result("b", "ok"),
    ];
    let sent = send(&edited);
    assert_eq!(sent.unsent, 1);
    assert!(
        sent.body["messages"][1]["tool_calls"][0]
            .get("extra_content")
            .is_none()
    );

    // A fragment with a held id, or with neither id nor index, continues the call.
    let fragments = stream(&[
        chunk(json!([call("a", "shell", r#"{"command""#)])),
        chunk(json!([{"function":{"arguments":r#":"pwd"}"#}}])),
        stop.clone(),
    ]);
    let result = decode(&fragments).unwrap();
    assert_eq!(result.message.tool_calls.len(), 1);
    assert_eq!(
        result.message.tool_calls[0].function.arguments,
        r#"{"command":"pwd"}"#
    );

    // An `extra_content` that arrives before `id` stays with its call; repeating
    // it across fragments does not inflate the retained byte count.
    let early = stream(&[
        chunk(json!([{"index":0,"extra_content":extra,"function":{"arguments":"{"}}])),
        chunk(
            json!([{"index":0,"id":"early","extra_content":extra,"function":{"name":"shell","arguments":"}"}}]),
        ),
        stop.clone(),
    ]);
    let early = decode(&early).unwrap().message;
    assert_eq!(
        early.provider_state.as_ref().unwrap().output,
        [json!({"type":"tool_call","id":"early","extra_content":extra})]
    );

    // An unanchored fragment with neither index nor id fails when no call exists,
    // and a non-object tool call entry fails even after a valid call.
    let orphan = stream(&[
        chunk(json!([{"function":{"arguments":"{}"}}])),
        stop.clone(),
    ]);
    assert_eq!(decode(&orphan).unwrap_err().name(), "InvalidToolCall");
    let non_object_call = stream(&[
        chunk(json!([call("a", "shell", "{}")])),
        chunk(json!([123])),
        stop.clone(),
    ]);
    assert_eq!(
        decode(&non_object_call).unwrap_err().name(),
        "InvalidToolCall"
    );

    // Unindexed calls enforce `CALL_LIMIT`.
    let too_many: Vec<_> = (0..=conversation::CALL_LIMIT)
        .map(|i| chunk(json!([call(&format!("c{i}"), "shell", "{}")])))
        .chain([stop.clone()])
        .collect();
    assert_eq!(decode(&stream(&too_many)).unwrap_err().name(), "ToolLimit");

    // Tool calls that end with `tool_calls` and no call are still a contradiction.
    let empty = stream(&[
        json!({"choices":[{"index":0,"delta":{"content":"x"},"finish_reason":"tool_calls"}]}),
    ]);
    assert_eq!(decode(&empty).unwrap_err().name(), "InconsistentFinish");

    // Non-object `extra_content` is malformed; exceeding `REPLAY_LIMIT` across
    // calls is a non-retryable `ResponseLimit`.
    let non_object = json!({"id":"bad","type":"function","function":{"name":"shell","arguments":"{}"},"extra_content":"sig"});
    assert_eq!(
        decode(&stream(&[chunk(json!([non_object])), stop.clone()]))
            .unwrap_err()
            .name(),
        "InvalidToolCall"
    );
    let piece = json!({"google":{"thought_signature":"x".repeat(200_000)}});
    let huge: Vec<_> = (0..11)
        .map(|i| {
            let mut c = call(&format!("s{i}"), "shell", "{}");
            c["extra_content"] = piece.clone();
            chunk(json!([c]))
        })
        .chain([stop])
        .collect();
    assert_eq!(decode(&stream(&huge)).unwrap_err().name(), "ResponseLimit");
}
#[test]
fn calls_that_cannot_be_sent_back_are_repaired_or_retried() {
    let decode = |calls: Value| {
        let event = json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
        decode(&stream(&[event]))
    };
    let call = |index: usize, id: &str, name: &str, arguments: &str| json!({"index":index,"id":id,"function":{"name":name,"arguments":arguments}});
    // Arguments that are a JSON object are kept, even if they cannot run.
    let result = decode(json!([
        call(0, "ok", "shell", r#"{"command":"pwd"}"#),
        call(1, "fields", "shell", "{}"),
        call(2, "tool", "edit", r#"{"path":"a"}"#),
        call(3, "json", "shell", r#"{"command":"ls"#),
        call(4, "array", "shell", "[1]"),
    ]))
    .unwrap();
    let arguments: Vec<_> = (result.message.tool_calls.iter())
        .map(|c| c.function.arguments.as_str())
        .collect();
    assert_eq!(
        arguments,
        [r#"{"command":"pwd"}"#, "{}", r#"{"path":"a"}"#, "{}", "{}"]
    );
    let ids: Vec<_> = result.replaced.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["json", "array"]);
    assert_eq!(
        result.replaced[0].1,
        "the arguments are not valid JSON (EOF while parsing a string at line 1 column 14), \
             so they were replaced with {}. They were: \"{\\\"command\\\":\\\"ls\""
    );
    let why = &result.replaced[1].1;
    assert!(why.starts_with("the arguments are not a JSON object,"));
    // Arguments past the limit are dropped as they stream.
    let long = "x".repeat(conversation::ARGUMENT_LIMIT);
    let more = json!({"index":0,"function":{"arguments":"y"}});
    let result = decode(json!([call(0, "long", "shell", &long), more])).unwrap();
    assert_eq!(result.message.tool_calls[0].function.arguments, "{}");
    let why = &result.replaced[0].1;
    assert!(why.starts_with("the arguments passed 64 KiB,"));
    assert!(why.ends_with(&format!("They began: \"{}\"", "x".repeat(256))));
    // Fragments may repeat the whole id and name; arguments add up.
    let calls = json!([
        call(0, "c", "shell", r#"{"command""#),
        call(0, "c", "shell", r#":"pwd"}"#),
        {"index":0,"id":"","function":{"name":"","arguments":""}},
    ]);
    let result = decode(calls).unwrap();
    let (got, function) = (
        &result.message.tool_calls[0],
        &result.message.tool_calls[0].function,
    );
    let got = (
        got.id.as_str(),
        function.name.as_str(),
        function.arguments.as_str(),
    );
    assert_eq!(got, ("c", "shell", r#"{"command":"pwd"}"#));
    // A call without a usable ID, or one too many, cannot be answered.
    let args = r#"{"command":"pwd"}"#;
    for (calls, error) in [
        (json!([call(0, "", "shell", args)]), "InvalidToolCall"),
        (json!([call(0, "a", "", args)]), "InvalidToolCall"),
        (json!([call(0, "a", "she ll", args)]), "InvalidToolCall"),
        (
            json!([call(0, &"a".repeat(257), "shell", args)]),
            "InvalidToolCall",
        ),
        (
            json!([call(0, "a", "shell", args), call(1, "a", "shell", args)]),
            "DuplicateToolCall",
        ),
        (
            json!([call(conversation::CALL_LIMIT, "a", "shell", args)]),
            "ToolLimit",
        ),
    ] {
        assert_eq!(decode(calls).unwrap_err().name(), error);
    }
}
#[test]
fn a_bare_terminator_without_choices_is_a_truncation() {
    // OpenCode Go can end a failed stream with a terminator frame that
    // carries no choices and no accounting. Nothing was appended, so it
    // is a truncated reply the caller retries, not a protocol fault.
    let half = "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"half\"}}]}\n\n";
    for end in [
        r#"{"choices":[],"usage":null}"#,
        r#"{"choices":[]}"#,
        r#"{"usage":null}"#,
    ] {
        let decoder = fed(&format!("{half}data: {end}\n\n"));
        assert_eq!(
            decoder.result().unwrap_err().name(),
            "IncompleteStream",
            "{end}"
        );
    }
}
#[test]
fn llama_cpp_timings_and_streamed_bytes_are_kept() {
    let d = fed(concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"hm\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\",\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"type\":\"function\",\"function\":{\"name\":\"shell\",\"arguments\":\"{}\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":9},\"timings\":{\"cache_n\":900,\"prompt_n\":100,\"prompt_ms\":125.2,\"predicted_n\":9,\"predicted_ms\":200.0}}\n\n",
        "data: [DONE]\n\n",
    ));
    assert_eq!(d.streamed(), (4, 2), "text and arguments, then reasoning");
    let speed = d.result().unwrap().speed;
    assert_eq!(speed.encode.map(|r| (r.tokens, r.ms)), Some((100, 125)));
    assert_eq!(speed.decode.map(|r| (r.tokens, r.ms)), Some((9, 200)));
}
/// OpenCode's gateway refuses a replayed assistant message under its
/// thinking mode unless it carries `reasoning_content`, empty or not, and
/// ignores the `reasoning` every other chat backend reads.
#[test]
fn a_thinking_mode_backend_gets_its_reasoning_field_on_every_reply() {
    let mut thought = decode(concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"half\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ))
        .unwrap()
        .message;
    thought.provider_state = None;
    let mut calls = Message::text(Role::Assistant, String::new());
    calls.tool_calls = vec![Call::shell("c".into(), r#"{"command":"ls"}"#.into())];
    // A reply that streamed no thinking at all, followed by the user's
    // next prompt: the field goes back empty rather than absent.
    let history = [
        Message::text(Role::User, "look".into()),
        thought,
        calls,
        result("c", "out"),
        Message::text(Role::User, "go on".into()),
    ];
    let body = |reasoning| {
        let to = Target {
            reasoning,
            ..model()
        };
        request(&to, tool(), &history).unwrap().body
    };
    let content = body(Reasoning::Content);
    let messages = &content["messages"];
    assert_eq!(messages[1]["reasoning_content"], "half");
    assert!(messages[1].get("reasoning").is_none());
    assert_eq!(messages[2]["reasoning_content"], "");
    // Every other backend gets the field it streams, and only when there
    // is thinking to replay.
    let text = body(Reasoning::Text);
    let messages = &text["messages"];
    assert_eq!(messages[1]["reasoning"], "half");
    assert!(messages[1].get("reasoning_content").is_none());
    assert!(messages[2].get("reasoning").is_none());
    // Google's thought summaries are not sent back.
    let gemini = body(Reasoning::Gemini);
    assert!(gemini["messages"][1].get("reasoning").is_none());
    // Nothing else in the request moves: only the reasoning field differs.
    let (mut before, mut after) = (content.clone(), text.clone());
    for body in [&mut before, &mut after] {
        body.as_object_mut().unwrap().remove("messages");
    }
    assert_eq!(before, after);
}
/// A target at `endpoint` serving `model`, with the Standard dialect's field.
fn served(endpoint: &'static str, model: &'static str) -> Target<'static> {
    Target {
        endpoint,
        model,
        ..Target::default()
    }
}
/// `messages` as the harness sends them. Only this path drops the state of a
/// reply that came from another endpoint or model, so the field it recorded
/// cannot follow the reply there.
fn outgoing(to: &Target, messages: &[Message]) -> Request {
    crate::request(
        Wire::ChatCompletions,
        to,
        tool(),
        messages,
        &mut Urls::default(),
        lh_testkit::sha256,
    )
    .unwrap()
}
/// `reply` as the harness records it: the endpoint and model that streamed it,
/// and the hash of the request that came before it.
fn recorded(to: &Target, before: &[Message], mut reply: Message) -> Message {
    let first = outgoing(to, before);
    let state = reply.provider_state.as_mut().unwrap();
    (state.endpoint, state.model) = (to.endpoint.into(), to.model.into());
    state.prefix = first.prefix;
    reply
}
/// A reply's reasoning goes back under the name its server streamed it in: a
/// server that streams `reasoning_content` may read only that back, so text
/// sent as `reasoning` is dropped and the turn loses its own thinking.
#[test]
fn a_replies_reasoning_goes_back_under_the_field_its_server_streamed() {
    let to = served("https://a", "m");
    let before = [Message::text(Role::User, "go".into())];
    // The stream carries its reasoning in one field, then answers.
    let streamed = |field: &str| {
        let mut delta = Map::new();
        delta.insert(field.into(), Value::from("think"));
        stream(&[
            json!({"choices":[{"index":0,"delta":delta}]}),
            json!({"choices":[{"index":0,"delta":{"content":"answer"},"finish_reason":"stop"}]}),
        ])
    };

    // A server that streamed `reasoning_content` gets it back, and nothing
    // under `reasoning`.
    let reply = recorded(
        &to,
        &before,
        decode(&streamed("reasoning_content")).unwrap().message,
    );
    let state = reply.provider_state.as_ref().unwrap();
    assert_eq!(
        state.reasoning_field,
        Some(ReasoningField::ReasoningContent)
    );
    assert!(state.output.is_empty(), "the field alone is the state");
    let body = outgoing(&to, &[before[0].clone(), reply]).body;
    assert_eq!(body["messages"][1]["reasoning_content"], "think");
    assert!(body["messages"][1].get("reasoning").is_none());

    // A server that streamed `reasoning` reads it back unchanged.
    let reply = recorded(
        &to,
        &before,
        decode(&streamed("reasoning")).unwrap().message,
    );
    let state = reply.provider_state.as_ref().unwrap();
    assert_eq!(state.reasoning_field, Some(ReasoningField::Reasoning));
    let body = outgoing(&to, &[before[0].clone(), reply]).body;
    assert_eq!(body["messages"][1]["reasoning"], "think");
    assert!(body["messages"][1].get("reasoning_content").is_none());

    // A dialect with a field of its own wins over the recorded one, even
    // where the server streamed the other name.
    let opencode = Target {
        reasoning: crate::request::reasoning(lh_core::model::Dialect::OpenCode),
        ..served("https://a", "m")
    };
    let reply = recorded(
        &to,
        &before,
        decode(&streamed("reasoning")).unwrap().message,
    );
    let body = outgoing(&opencode, &[before[0].clone(), reply]).body;
    assert_eq!(body["messages"][1]["reasoning_content"], "think");
    assert!(body["messages"][1].get("reasoning").is_none());
}
/// The state of a reply holds only where it came from: another model or
/// endpoint never streamed that name, so the text goes where every chat
/// backend reads it.
#[test]
fn a_streamed_field_does_not_follow_a_reply_elsewhere() {
    let to = served("https://a", "m");
    let before = [Message::text(Role::User, "go".into())];
    let reply = recorded(
        &to,
        &before,
        decode(&stream(&[
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"think"}}]}),
            json!({"choices":[{"index":0,"delta":{"content":"answer"},"finish_reason":"stop"}]}),
        ]))
        .unwrap()
        .message,
    );
    let history = [before[0].clone(), reply];

    // The endpoint and model that streamed it read the field they streamed.
    let body = outgoing(&to, &history).body;
    assert_eq!(body["messages"][1]["reasoning_content"], "think");

    // Another model, or another endpoint, gets the text under `reasoning`.
    for elsewhere in [served("https://a", "n"), served("https://b", "m")] {
        let body = outgoing(&elsewhere, &history).body;
        assert_eq!(body["messages"][1]["reasoning"], "think");
        assert!(body["messages"][1].get("reasoning_content").is_none());
    }
}
/// A reply that streamed no details keeps the field name alone, and that is a
/// state: it round-trips, and it holds only while the text it names is there
/// to send.
#[test]
fn a_state_of_the_streamed_field_alone_round_trips_and_validates() {
    let mut message = Message::text(Role::Assistant, "answer".into());
    message.reasoning = Some("think".into());
    let mut state = Replay::new(Wire::ChatCompletions, Vec::new());
    state.reasoning_field = Some(ReasoningField::ReasoningContent);
    message.provider_state = Some(state);
    assert!(validate_replay(&message).is_ok());

    let encoded = serde_json::to_value(&message).unwrap();
    assert_eq!(encoded["provider_state"]["output"], json!([]));
    assert_eq!(
        encoded["provider_state"]["reasoning_field"],
        "reasoning_content"
    );
    let round_tripped: Message = serde_json::from_value(encoded).unwrap();
    assert_eq!(round_tripped, message);

    // The name with no text under it is no state: nothing goes back.
    let mut silent = message.clone();
    silent.reasoning = None;
    let mut blank = message.clone();
    blank.reasoning = Some(String::new());
    for rejected in [silent, blank] {
        assert_eq!(
            validate_replay(&rejected).unwrap_err().name(),
            "IncompatibleContinuation"
        );
    }

    // Nor is the text without a name.
    let mut unnamed = message.clone();
    unnamed.provider_state.as_mut().unwrap().reasoning_field = None;
    assert_eq!(
        validate_replay(&unnamed).unwrap_err().name(),
        "IncompatibleContinuation"
    );
}
#[test]
fn reasoning_deltas_are_stored_and_replayed() {
    let d = fed(concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"think\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"think\"}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"ing\"}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.summary\",\"summary\":\" more\"},{\"type\":\"reasoning.encrypted\",\"data\":\"opaque\"}]}}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ));
    let result = d.result().unwrap();
    assert_eq!(d.shown().1, "thinking more");
    assert_eq!(result.message.content.as_deref(), Some("answer"));
    assert_eq!(result.message.reasoning.as_deref(), Some("thinking more"));
    let to = Target {
        max_tokens: Some(16),
        ..model()
    };
    let replayed = [after(&[], result.message.clone())];
    let sent = request(&to, tool(), &replayed).unwrap().body;
    // The details go back in place of the text; without them, the text.
    let details = json!([
        {"type":"reasoning.text","text":"think"},
        {"type":"reasoning.summary","summary":" more"},
        {"type":"reasoning.encrypted","data":"opaque"},
    ]);
    assert_eq!(sent["messages"][0]["reasoning_details"], details);
    assert!(sent["messages"][0].get("reasoning").is_none());
    // Details that came after another prefix do not go; the text does.
    let mut text = result.message;
    let elsewhere = body(std::slice::from_ref(&text));
    text.provider_state = None;
    for body in [elsewhere, body(&[text])] {
        let sent = &body["messages"][0];
        assert!(sent.get("reasoning_details").is_none());
        assert_eq!(sent["reasoning"], "thinking more");
    }
}
/// OpenRouter streams Claude's thinking in fragments of one detail and
/// sends its signature last.
fn openrouter(details: &[Value]) -> String {
    let delta =
        |details: &Value| json!({"choices":[{"index":0,"delta":{"reasoning_details":[details]}}]});
    let mut events: Vec<_> = details.iter().map(delta).collect();
    let call =
        json!({"index":0,"id":"c","type":"function","function":{"name":"shell","arguments":"{}"}});
    events.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[call],"reasoning_details":[]},"finish_reason":"tool_calls"}]}));
    stream(&events)
}
#[test]
fn reasoning_details_are_joined_by_index_and_sent_back_with_their_signature() {
    let text = |text: &str, index: u64| json!({"type":"reasoning.text","text":text,"signature":null,"format":"anthropic-claude-v1","index":index});
    let signed = |index: u64| json!({"type":"reasoning.text","signature":"c2ln","format":"anthropic-claude-v1","index":index});
    let encrypted = json!({"type":"reasoning.encrypted","data":"b3Bh","format":"anthropic-claude-v1","index":1});
    let stream = openrouter(&[
        text("Let ", 0),
        text("me see.", 0),
        signed(0),
        encrypted.clone(),
        text("Again.", 2),
        signed(2),
    ]);
    let joined = |text: &str, index: u64| json!({"type":"reasoning.text","text":text,"signature":"c2ln","format":"anthropic-claude-v1","index":index});
    let details = vec![joined("Let me see.", 0), encrypted, joined("Again.", 2)];
    for width in [1, 7, 64, 4096] {
        let mut d = Decoder::default();
        feed(&mut d, stream.as_bytes(), width).unwrap();
        assert_eq!(d.shown().1, "Let me see.Again.");
        let message = d.result().unwrap().message;
        let state = Some(Replay::new(Wire::ChatCompletions, details.clone()));
        assert_eq!(message.provider_state, state);
        let message = after(&[], message);
        // The reply goes back as it came, and later requests extend it.
        let first = body(std::slice::from_ref(&message));
        let second = body(&[message, result("c", "exit 0")]);
        assert_eq!(first["messages"][0]["reasoning_details"], json!(details));
        assert_eq!(second["messages"][0], first["messages"][0]);
    }
}
#[test]
fn reasoning_details_are_bounded_and_typed() {
    let decode = |details: Vec<Value>| {
        let mut d = Decoder::default();
        feed(&mut d, openrouter(&details).as_bytes(), 4096)?;
        d.result()
    };
    let output = |details| {
        decode(details)
            .unwrap()
            .message
            .provider_state
            .unwrap()
            .output
    };
    let encrypted =
        |index: usize, data: &str| json!({"type":"reasoning.encrypted","data":data,"index":index});
    // As many details as a reply may hold, and no more.
    let most: Vec<_> = (0..ITEM_LIMIT).map(|i| encrypted(i, "x")).collect();
    assert_eq!(output(most.clone()).len(), ITEM_LIMIT);
    let more = [most, vec![encrypted(ITEM_LIMIT, "x")]].concat();
    assert_eq!(decode(more).unwrap_err().name(), "ResponseLimit");
    // Fragments of one detail count all their bytes.
    let piece = "x".repeat(250_000);
    let fragments = (0..9).map(|_| encrypted(0, &piece)).collect();
    assert_eq!(decode(fragments).unwrap_err().name(), "ResponseLimit");
    let output8 = output((0..8).map(|_| encrypted(0, &piece)).collect());
    assert_eq!(output8[0]["data"].as_str().unwrap().len(), 8 * piece.len());
    // Details of another type, or with none, are skipped, as their text is.
    for detail in [json!({"text":"a"}), json!({"type":"thinking","text":"a"})] {
        assert_eq!(decode(vec![detail]).unwrap().message.provider_state, None);
    }
    let other = json!({"type":"other","index":0});
    assert_eq!(output(vec![encrypted(0, "a"), other]), [encrypted(0, "a")]);
    // A fragment that is not an object is not a detail at all.
    assert_eq!(
        decode(vec![json!("a")]).unwrap_err().name(),
        "InvalidResponse"
    );
    // A fragment joins the detail with its index and type, and no other.
    let fragment = json!({"type":"reasoning.encrypted","signature":"s","index":0});
    let joined = json!({"type":"reasoning.encrypted","data":"a","signature":"s","index":0});
    assert_eq!(output(vec![encrypted(0, "a"), fragment]), [joined]);
    let text = json!({"type":"reasoning.text","text":"b","index":0});
    assert_eq!(
        output(vec![encrypted(0, "a"), text.clone()]),
        [encrypted(0, "a"), text]
    );
}
#[test]
fn details_go_back_only_after_the_prefix_they_came_after() {
    let reply = |n: usize, call: bool| {
        let mut reply = Message::text(Role::Assistant, format!("reply {n}"));
        reply.reasoning = Some("t".into());
        let detail = json!({"type":"reasoning.text","text":"t","signature":format!("s{n}")});
        reply.provider_state = Some(Replay::new(Wire::ChatCompletions, vec![detail]));
        if call {
            reply.tool_calls = vec![Call::shell(format!("c{n}"), "{}".into())];
        }
        reply
    };
    // Each reply records the prefix of the request it answered.
    let mut messages = vec![
        Message::text(Role::System, "rules".into()),
        Message::text(Role::User, "go".into()),
    ];
    messages.push(after(&messages, reply(1, true)));
    messages.push(result("c1", "exit 0"));
    messages.push(after(&messages, reply(2, false)));
    // Which replies a request sends with their details; the others go
    // with their text instead.
    let sent = |messages: &[Message], tools: Vec<Value>| -> Vec<bool> {
        let body = request(&model(), tools, messages).unwrap().body;
        let replies = body["messages"].as_array().unwrap().iter();
        (replies.filter(|m| m["role"] == "assistant"))
            .map(|m| {
                let details = m.get("reasoning_details").is_some();
                assert_eq!(m.get("reasoning").is_some(), !details, "{m}");
                details
            })
            .collect()
    };
    assert_eq!(sent(&messages, tool()), [true, true]);
    let mut next = messages.clone();
    next.push(Message::text(Role::User, "more".into()));
    assert_eq!(sent(&next, tool()), [true, true]);
    // New instructions or tools, or an edit before both, stop both.
    let changed = |n: usize, message: Message| {
        let mut changed = messages.clone();
        changed[n] = message;
        changed
    };
    let rules = changed(0, Message::text(Role::System, "new rules".into()));
    assert_eq!(sent(&rules, tool()), [false, false]);
    assert_eq!(sent(&messages, shell(61)), [false, false]);
    let edited = changed(1, Message::text(Role::User, "go on".into()));
    assert_eq!(sent(&edited, tool()), [false, false]);
    // An edit between them stops only the later one.
    let mut between = changed(3, result("c1", "edited"));
    assert_eq!(sent(&between, tool()), [true, false]);
    // The request counts the replies it sends with neither.
    let unsent = |messages: &[Message]| send(messages).unsent;
    assert_eq!([&messages, &rules, &between].map(|m| unsent(m)), [0, 0, 0]);
    between[4].reasoning = None;
    assert_eq!(unsent(&between), 1);
    // A compaction keeps the summary after its prompt alone: it no
    // longer has the prefix it came after.
    let prompt = Message::text(Role::User, "Summarize.".into());
    let before = [&messages[..], std::slice::from_ref(&prompt)].concat();
    let summary = after(&before, reply(3, false));
    assert_eq!(
        sent(&[messages[0].clone(), prompt, summary], tool()),
        [false]
    );
    // A reply after the change came after the new prefix: it goes back.
    let mut edited = edited;
    edited.push(Message::text(Role::User, "more".into()));
    edited.push(after(&edited, reply(4, false)));
    assert_eq!(sent(&edited, tool()), [false, false, true]);
}
#[test]
fn a_recorded_reply_state_must_be_reasoning_details() {
    let reply = |output: Vec<Value>| {
        let mut message = Message::text(Role::Assistant, "hi".into());
        message.provider_state = Some(Replay::new(Wire::ChatCompletions, output));
        message
    };
    let with_call = |output: Vec<Value>| {
        let mut message = reply(output);
        message.tool_calls = vec![Call::shell("c1".into(), "{}".into())];
        message
    };
    let detail = json!({"type":"reasoning.text","text":"t","signature":"s"});
    let call_extra =
        json!({"type":"tool_call","id":"c1","extra_content":{"google":{"thought_signature":"s"}}});
    assert!(validate_replay(&reply(vec![detail.clone()])).is_ok());
    assert!(validate_replay(&with_call(vec![call_extra.clone()])).is_ok());
    let mut user = reply(vec![detail.clone()]);
    user.role = Role::User;
    let responses = json!({"type":"reasoning","id":"rs","summary":[]});
    let long = json!({"type":"reasoning.encrypted","data":"x".repeat(REPLAY_LIMIT)});
    let bad_shape = json!({"type":"tool_call","id":"c1","extra_content":"sig"});
    let extra_key = json!({"type":"tool_call","id":"c1","extra_content":{},"other":1});
    for message in [
        user,
        reply(Vec::new()),
        reply(vec![responses]),
        reply(vec![detail; ITEM_LIMIT + 1]),
        reply(vec![long]),
        // A call extra must name an existing call ID once, with an object payload.
        reply(vec![call_extra.clone()]),
        with_call(vec![call_extra.clone(), call_extra]),
        with_call(vec![bad_shape]),
        with_call(vec![extra_key]),
    ] {
        let error = validate_replay(&message).unwrap_err();
        assert_eq!(error.name(), "IncompatibleContinuation");
        let sent = request(&model(), tool(), &[message]);
        assert_eq!(sent.unwrap_err().name(), "IncompatibleContinuation");
    }
}
#[test]
fn a_semantic_finish_and_a_refusal_are_replies_the_provider_ended() {
    // Both names must be final: the same request gets the same reply.
    let length = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cut\"},\"finish_reason\":\"length\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let cut = length.strip_suffix("data: [DONE]\n\n").unwrap();
    for (stream, terminal) in [(cut, false), (length, true)] {
        let d = fed(stream);
        assert_eq!(d.terminal(), terminal);
        assert_eq!(d.result().unwrap_err().name(), "IncompleteResponse");
    }
    let refusal = "data: {\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"no\"}}]}\n\n";
    assert_eq!(decode(refusal).unwrap_err().name(), "ProviderRefusal");
}
#[test]
fn output_after_terminal_event_is_rejected_but_empty_accounting_is_kept() {
    let rejected = json!([
        {"content":"b"}, {"tool_calls":[]}, {"reasoning":"late thought"},
        {"reasoning_content":"late thought"},
        {"reasoning_details":[{"type":"reasoning.encrypted","data":"opaque","index":0}]},
        {"refusal":"no"}, {"function_call":{"name":"shell","arguments":"{}"}},
    ]);
    let accepted = json!([
        {"content":"","role":"assistant"}, {"content":null},
        {"refusal":null,"function_call":null},
        {"reasoning":null,"reasoning_content":null,"reasoning_details":null},
        {"reasoning":"","reasoning_content":"","reasoning_details":[]},
    ]);
    let cases = [(rejected, false), (accepted, true)];
    for (deltas, accepted) in cases {
        for delta in deltas.as_array().unwrap() {
            let terminal =
                json!({"choices":[{"index":0,"delta":{"content":"a"},"finish_reason":"stop"}]});
            let accounting = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"stop","native_finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}});
            let result = decode(&stream(&[terminal, accounting]));
            if accepted {
                let result = result.unwrap();
                assert_eq!(result.message.content.as_deref(), Some("a"));
                assert_eq!(result.usage.unwrap().prompt_tokens, 5);
            } else {
                assert_eq!(result.unwrap_err().name(), "InvalidStream", "{delta}");
            }
        }
    }
}

#[test]
fn blank_completed_replies_name_whether_they_reasoned() {
    // A reply that only thought can be gone on from; one with nothing at
    // all has nothing to keep.
    for text in ["", " \n"] {
        for (reasoning, name) in [("", "EmptyResponse"), ("only thinking", "ReasoningOnly")] {
            let chunk = json!({"choices":[{"index":0,"delta":{"content":text,"reasoning":reasoning},"finish_reason":"stop"}]});
            assert_eq!(
                fed(&stream(&[chunk])).result().unwrap_err().name(),
                name,
                "{text:?} {reasoning:?}"
            );
        }
    }
}
#[test]
fn a_reasoning_only_reply_names_the_field_its_reasoning_came_in() {
    // What a reply that stopped short keeps goes back under this name.
    for (key, field) in [
        ("reasoning_content", ReasoningField::ReasoningContent),
        ("reasoning", ReasoningField::Reasoning),
    ] {
        let chunk =
            json!({"choices":[{"index":0,"delta":{key:"thinking"},"finish_reason":"stop"}]});
        let decoder = fed(&stream(&[chunk]));

        assert_eq!(decoder.result().unwrap_err().name(), "ReasoningOnly");
        assert_eq!(decoder.reasoning_field(), Some(field), "{key}");
    }
}
#[test]
fn a_reasoning_only_partial_reply_sends_an_empty_content() {
    // A reply that stopped short carries no answer content, but some servers
    // require every assistant message to carry a content string.
    let before = [Message::text(Role::User, "go".into())];
    for (field, key) in [
        (ReasoningField::ReasoningContent, "reasoning_content"),
        (ReasoningField::Reasoning, "reasoning"),
    ] {
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.content = None;
        reply.reasoning = Some("thinking".into());
        let mut state = Replay::new(Wire::ChatCompletions, Vec::new());
        state.reasoning_field = Some(field);
        reply.provider_state = Some(state);

        let body = body(&[before[0].clone(), reply]);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "", "{key}");
        assert_eq!(messages[1][key], "thinking", "{key}");
    }
}
#[test]
fn a_streamed_error_keeps_its_words_nested_or_alone() {
    for payload in [
        json!({"error": {"message": "overloaded"}}),
        json!({"error": "overloaded"}),
        json!([{"error": {"code": 500, "message": "overloaded", "status": "INTERNAL"}}]),
    ] {
        let body = format!("data: {payload}\n\n");
        let mut decoder = Decoder::default();
        let result = crate::decode(&mut decoder, body.as_bytes(), &mut |_, _| Ok(()));
        assert_eq!(result.unwrap_err().name(), "ProviderError");
        assert_eq!(
            decoder
                .provider()
                .and_then(|failure| failure.message.as_deref()),
            Some("overloaded")
        );
    }
    let mut decoder = Decoder::default();
    let result = crate::decode(&mut decoder, b"data: []\n\n".as_slice(), &mut |_, _| Ok(()));
    assert_eq!(result.unwrap_err().name(), "InvalidStream");
}

#[test]
fn empty_refusal_and_empty_reasoning_do_not_break_or_shadow_fallback_fields() {
    let chunks = [
        json!({"choices":[{"index":0,"delta":{"role":"assistant","refusal":"","reasoning":"","reasoning_content":"step 1"}}]}),
        json!({"choices":[{"index":0,"delta":{"reasoning":"","reasoning_details":[{"type":"reasoning.text","index":0,"text":" step 2"}]}}]}),
        json!({"choices":[{"index":0,"delta":{"content":"answer","refusal":""},"finish_reason":"stop"}]}),
        json!({"choices":[{"index":0,"delta":{"refusal":""},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}),
    ];
    let reply = fed(&stream(&chunks)).result().unwrap();
    assert_eq!(reply.message.content.as_deref(), Some("answer"));
    assert_eq!(reply.message.reasoning.as_deref(), Some("step 1 step 2"));
    assert_eq!(reply.usage.unwrap().completion_tokens, 5);
}

#[test]
fn content_filter_maps_to_refusal_and_incomplete_preserves_bounded_reason() {
    let filter = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"nope\"},\"finish_reason\":\"content_filter\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let cut_filter = filter.strip_suffix("data: [DONE]\n\n").unwrap();
    for (raw, terminal) in [(cut_filter, false), (filter, true)] {
        let d = fed(raw);
        assert_eq!(d.terminal(), terminal);
        assert_eq!(d.result().unwrap_err().name(), "ProviderRefusal");
    }

    let length = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cut\"},\"finish_reason\":\"length\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let err = fed(length).result().unwrap_err();
    assert_eq!(err.name(), Error::INCOMPLETE_RESPONSE);
    assert!(
        err.facts()
            .contains(&crate::error::Fact::Detail("reason", "length".into()))
    );

    let long_reason = "r".repeat(256);
    let long_chunk =
        json!({"choices":[{"index":0,"delta":{"content":"cut"},"finish_reason":long_reason}]});
    let err = fed(&stream(&[long_chunk])).result().unwrap_err();
    assert_eq!(err.name(), Error::INCOMPLETE_RESPONSE);
    assert!(err.facts().contains(&crate::error::Fact::Detail(
        "reason",
        "r".repeat(crate::REASON_LIMIT)
    )));
}

#[test]
fn chat_decoder_limit_matches_replay_limit_and_streams_deduplicated_call_names() {
    assert_eq!(Decoder::LIMIT, REPLAY_LIMIT);

    // A single SSE frame larger than the old 256 KiB cap now succeeds.
    let big = "a".repeat(300 * 1024);
    let frame = json!({"choices":[{"index":0,"delta":{"reasoning_details":[{"type":"reasoning.encrypted","index":0,"data":big}],"content":"ok"},"finish_reason":"stop"}]});
    let reply = decode(&stream(&[frame])).unwrap();
    assert_eq!(reply.message.content.as_deref(), Some("ok"));

    // Repeated call names across fragments are recorded once per call, in order.
    let chunks = [
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"shell","arguments":"{\"command\":"}}]}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"shell","arguments":"\"ls\"}"}}]}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"c2","type":"function","function":{"name":"mcp","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
    ];
    let dec = fed(&stream(&chunks));
    assert_eq!(dec.out().calls, ["shell", "mcp"]);
    dec.result().unwrap();
}
