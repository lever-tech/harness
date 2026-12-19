use super::*;
use crate::conversation::User;
use crate::feed;
fn tool() -> Vec<Value> {
    let prompt = include_str!("../../../config/src/prompts/shell.md");
    vec![conversation::shell_schema(
        "shell",
        prompt,
        60.into(),
        86_400.into(),
        &[],
        "",
        lh_core::argv::InputMode::Arg,
    )]
}
fn sent(messages: &[Message]) -> Result<Value> {
    effort(messages, None)
}
fn effort(messages: &[Message], effort: Option<Effort>) -> Result<Value> {
    let to = Target {
        model: "test",
        effort,
        ..Target::default()
    };
    request(&to, tool(), messages, &Urls::default()).map(|request| request.body)
}
fn events(values: &[Value]) -> String {
    values.iter().map(|v| format!("data: {v}\n\n")).collect()
}
fn decoder(stream: &str) -> Result<Decoder> {
    let mut d = Decoder::default();
    feed(&mut d, stream.as_bytes(), 64)?;
    Ok(d)
}
#[test]
fn terminal_items_supply_late_encrypted_reasoning_and_unstreamed_items_exactly() {
    let earlier = json!({"id":"r", "type":"reasoning", "summary":[], "encrypted_content":null});
    let final_reasoning =
        json!({"id":"r", "type":"reasoning", "summary":[], "encrypted_content":"sealed"});
    let message = json!({"id":"m", "type":"message", "role":"assistant", "status":"completed",
            "content":[{"type":"output_text", "text":"answer"}]});
    for streamed in [false, true] {
        let mut values = vec![json!({"type":"response.created", "response":{"id":"resp"}})];
        if streamed {
            values.extend([
                json!({"type":"response.output_item.added", "output_index":0,"item":earlier}),
                json!({"type":"response.output_item.done", "output_index":0,"item":earlier}),
            ]);
        }
        let output = json!([final_reasoning, message]);
        values
            .push(json!({"type":"response.completed", "response":{"id":"resp", "output":output}}));
        let decoded = decoder(&events(&values)).unwrap().result().unwrap();
        assert_eq!(
            decoded.message.provider_state.as_ref().unwrap().output,
            output.as_array().unwrap().clone()
        );
        let body = sent(&[decoded.message.into()]).unwrap();
        assert_eq!(body["input"], output);
    }
}

#[test]
fn terminal_reconciliation_rejects_identity_content_reordering_and_duplicate_conflicts() {
    let message = json!({"id":"m","type":"message","role":"assistant", "status":"completed",
            "content":[{"type":"output_text","text":"answer"}]});
    let mut changed = message.clone();
    changed["content"][0]["text"] = json!("different");
    let mut identity = message.clone();
    identity["id"] = json!("other");
    for output in [
        json!([changed]),
        json!([identity]),
        json!([]),
        json!([message, message]),
    ] {
        let values = [
            json!({"type":"response.created","response":{"id":"resp"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":message}),
            json!({"type":"response.output_item.done","output_index":0,"item":message}),
            json!({"type":"response.completed","response":{"id":"resp","output":output}}),
        ];
        assert!(decoder(&events(&values)).is_err(), "{output}");
    }
    let output: Vec<_> = (0..65)
        .map(|n| {
            let mut item = message.clone();
            item["id"] = json!(format!("m{n}"));
            item
        })
        .collect();
    let values = [
        json!({"type":"response.created","response":{"id":"resp"}}),
        json!({"type":"response.completed","response":{"id":"resp","output":output}}),
    ];
    assert!(matches!(decoder(&events(&values)), Err(error) if error.name() == "ResponseLimit"));
}

#[test]
fn reasoning_effort_is_encoded_and_default_is_omitted() {
    let message = [Message::user("hi".into())];
    for (level, sent) in [
        (Effort::High, json!({"effort": "high", "summary": "auto"})),
        (Effort::Disabled, json!({"effort": "none"})),
    ] {
        assert_eq!(effort(&message, Some(level)).unwrap()["reasoning"], sent);
    }
    let body = effort(&message, Some(Effort::Default)).unwrap();
    assert!(body.get("reasoning").is_none());
}
#[test]
fn the_system_message_is_the_instructions_and_nothing_else_is_added() {
    let messages = [
        Message::system("be brief".into()),
        Message::user("hi".into()),
    ];
    let body = sent(&messages).unwrap();
    assert_eq!(body["instructions"], "be brief");
    let input = json!([{"type":"message","role":"user","content":"hi"}]);
    assert_eq!(body["input"], input);
}
#[test]
fn files_go_in_the_call_output_and_the_user_content() {
    let file = |sha: char, kind, name: Option<&str>| {
        let id = lh_core::value::Id::try_from(sha.to_string().repeat(64)).unwrap();
        let pixels = (kind == crate::media::Kind::Png).then_some((1, 1));
        let media = Media::new(kind, 10, pixels, id).unwrap();
        match name {
            Some(name) => media.named(name.into()).unwrap(),
            None => media,
        }
    };
    let png = crate::media::Kind::Png;
    let mut urls = Urls::default();
    for sha in ['a', 'b', 'c'] {
        urls.insert(lh_core::value::Id::try_from(sha.to_string().repeat(64)).unwrap(), format!("data:{sha}"));
    }
    let showing = |files: Vec<Media>| User {
        files,
        ..User::default()
    };
    let user = showing(vec![file('a', png, Some("x.png"))]);
    let call = Assistant {
        tool_calls: vec![Call::shell("c1".into(), "{}".into())],
        ..Assistant::text(String::new())
    };
    let viewed = conversation::ToolMessage {
        tool_call_id: "c1".into(),
        result: conversation::ToolResult::exited(0),
        content: "exit 0".into(),
        files: vec![file('b', png, None)],
    };
    let document = showing(vec![file('c', crate::media::Kind::Pdf, Some("x.pdf"))]);
    let messages = [user.into(), call.into(), viewed.into(), document.into()];
    let body = request(&Target::default(), tool(), &messages, &urls).unwrap().body;
    // A document goes as a file, under the user's name for it.
    let text = |text: &str| json!({"type":"input_text","text":text});
    let image = |url: &str| json!({"type":"input_image","image_url":url});
    let pdf = json!({"type":"input_file","filename":"x.pdf","file_data":"data:c"});
    let input = &body["input"];
    let label = text("x.pdf, application/pdf, 10 bytes");
    assert_eq!(input[3]["content"], json!([label, pdf]));
    let label = text("x.png, image/png 1x1, 10 bytes");
    assert_eq!(input[0]["content"], json!([label, image("data:a")]));
    let output = json!([text("exit 0"), image("data:b")]);
    assert_eq!(input[2]["output"], output);
    assert_eq!(body["parallel_tool_calls"], true);
}
fn stream() -> String {
    let item = json!({"id":"m","type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}],"status":"completed"});
    events(&[
        json!({"type":"response.created","response":{"id":"r"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":item}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":"r"}}),
    ])
}
#[test]
fn compact_terminal_replay_and_splits_and_a_modified_or_incomplete_replay_is_rejected() {
    let stream = stream();
    for width in [1, 2, 7, stream.len()] {
        let mut d = Decoder::default();
        feed(&mut d, stream.as_bytes(), width).unwrap();
        let result = d.result().unwrap();
        assert_eq!(result.message.content.as_deref(), Some("hello"));
        let mut message = result.message;
        assert!(sent(&[message.clone().into()]).is_ok());
        message.content = Some("different".into());
        assert!(sent(&[message.into()]).is_err());
    }
    let trailing = stream + "oops";
    assert!(feed(&mut Decoder::default(), trailing.as_bytes(), 64).is_err());
    let completed = json!({"type":"response.completed","response":{"id":"r"}});
    assert!(decoder(&events(&[completed])).is_err());
}
#[test]
fn reasoning_summary_deltas_are_streamed_but_not_replayed() {
    let message = json!({"id":"m","type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}],"status":"completed"});
    let reasoning = json!({"id":"r","type":"reasoning","summary":[{"type":"summary_text","text":"why not"}],"status":"completed"});
    let d = decoder(&events(&[
            json!({"type":"response.created","response":{"id":"resp"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"r","type":"reasoning","summary":[]}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"r","output_index":0,"summary_index":0,"delta":"why "}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"r","output_index":0,"summary_index":0,"delta":"not"}),
            json!({"type":"response.reasoning_summary_text.done","item_id":"r","output_index":0,"summary_index":0,"text":"why not"}),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"m","type":"message","role":"assistant","content":[],"status":"in_progress"}}),
            json!({"type":"response.output_text.delta","item_id":"m","output_index":1,"delta":"hello"}),
            json!({"type":"response.output_text.done","item_id":"m","output_index":1,"text":"hello"}),
            // An event type the API added since is passed over.
            json!({"type":"response.future_event","item_id":"m"}),
            json!({"type":"response.output_item.done","output_index":1,"item":message}),
            json!({"type":"response.completed","response":{"id":"resp","output":[reasoning,message]}}),
        ]))
        .unwrap();
    let mut result = d.result().unwrap();
    assert_eq!(d.shown().1, "why not");
    assert_eq!(result.message.content.as_deref(), Some("hello"));
    // Recorded as the model that wrote it, which alone reads it back.
    let state = result.message.provider_state.as_mut().unwrap();
    state.model = "test".into();
    let state = state.clone();
    assert_eq!(summary(&state).as_deref(), Some("why not"));
    let body = sent(&[result.message.into()]).unwrap();
    assert_eq!(body["input"], json!([reasoning, message]));

    // Hidden reasoning is still reasoning; a reply without any has none.
    let hidden = json!({"id":"r","type":"reasoning","summary":[],"encrypted_content":"x"});
    let replay = |output| Replay::new(Wire::OpenaiResponses, output);
    assert_eq!(summary(&replay(vec![hidden])).as_deref(), Some(""));
    assert_eq!(summary(&replay(vec![message.clone()])), None);
}
#[test]
fn summary_parts_stream_apart_as_they_replay() {
    let part = |n: usize| json!({"type":"response.reasoning_summary_part.added","item_id":"r","output_index":0,"summary_index":n,"part":{"type":"summary_text","text":""}});
    let delta = |n: usize, text: &str| json!({"type":"response.reasoning_summary_text.delta","item_id":"r","output_index":0,"summary_index":n,"delta":text});
    let reasoning = json!({"id":"r","type":"reasoning","summary":[{"type":"summary_text","text":"one"},{"type":"summary_text","text":"two"}]});
    let d = decoder(&events(&[
            json!({"type":"response.created","response":{"id":"resp"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"r","type":"reasoning","summary":[]}}),
            part(0),
            delta(0, "one"),
            part(1),
            delta(1, "two"),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        ]))
        .unwrap();
    let replay = Replay::new(Wire::OpenaiResponses, vec![reasoning]);
    assert_eq!(d.shown().1, summary(&replay).unwrap());
}
#[test]
fn a_cut_refusal_and_empty_reply_each_carry_their_own_name() {
    let created = json!({"type":"response.created","response":{"id":"r"}});
    let completed = json!({"type":"response.completed","response":{"id":"r"}});
    let item = |status: &str, content: Value| json!({"id":"m","type":"message","role":"assistant","status":status,"content":content});
    let done = |item: Value| {
        vec![
            created.clone(),
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            completed.clone(),
        ]
    };
    let after = |event: Value| vec![created.clone(), event];
    // A call ID the harness cannot send back is a dropped reply as well.
    let call = json!({"id":"i","type":"function_call","call_id":"","name":"shell","arguments":"{}","status":"completed"});
    for (values, name) in [
        // A cut stream names the provider's own end, and is final.
        (
            after(json!({"type":"response.incomplete","response":{"id":"r"}})),
            "IncompleteResponse",
        ),
        (done(item("in_progress", json!([]))), "IncompleteResponse"),
        // A refusal is final too, streamed or not.
        (
            after(
                json!({"type":"response.refusal.delta","item_id":"m","output_index":0,"content_index":0,"delta":"no"}),
            ),
            "ProviderRefusal",
        ),
        (
            done(item(
                "completed",
                json!([{"type":"refusal","refusal":"no"}]),
            )),
            "ProviderRefusal",
        ),
        // A completed reply with nothing to send was dropped, and is retried.
        (done(item("completed", json!([]))), "EmptyResponse"),
        (
            after(json!({"type":"response.completed","response":{"id":"r","output":[]}})),
            "EmptyResponse",
        ),
        (
            done(item(
                "completed",
                json!([{"type":"output_text","text":" \n"}]),
            )),
            "EmptyResponse",
        ),
        // One that only reasoned names that: it can be gone on from.
        (
            done(json!({"id":"r","type":"reasoning","status":"completed",
                "summary":[{"type":"summary_text","text":"why not"}]})),
            "ReasoningOnly",
        ),
        (done(call), "InvalidToolCall"),
    ] {
        let reply = decoder(&events(&values)).and_then(|d| d.result());
        assert_eq!(reply.err().unwrap().name(), name);
    }
}

#[test]
fn a_partial_usage_object_leaves_the_counts_unknown_not_the_reply_failed() {
    let message = json!({"id":"m","type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"answer"}]});
    for usage in [
        json!({"output_tokens": 1}),
        json!({"prompt_tokens": 3, "output_tokens": 1}),
        json!(7),
    ] {
        let values = [
            json!({"type":"response.created","response":{"id":"resp"}}),
            json!({"type":"response.completed","response":{"id":"resp",
                "output":[message.clone()],"usage":usage.clone()}}),
        ];
        let decoder = decoder(&events(&values)).unwrap();
        assert!(decoder.usage().is_none(), "{usage}");
        let reply = decoder.result().unwrap();
        assert_eq!(reply.message.content.as_deref(), Some("answer"));
    }
}

#[test]
fn completed_errors_top_level_request_id_unknown_items_and_benign_enrichments() {
    // 1. response.completed carrying an embedded error propagates ProviderError + details.
    let completed_err = [
        json!({"type":"response.created","response":{"id":"r1"}}),
        json!({"type":"response.completed","request_id":"req_outer","response":{
            "id":"r1","status":"completed",
            "error":{"code":"server_error","message":"backend hiccup"}
        }}),
    ];
    let mut dec = Decoder::default();
    let err = crate::decode(&mut dec, events(&completed_err).as_bytes(), &mut |_, _| {
        Ok(())
    })
    .err()
    .unwrap();
    assert_eq!(err.name(), Error::PROVIDER_ERROR);
    let failure = dec.provider().expect("provider failure");
    assert_eq!(failure.code.as_deref(), Some("server_error"));
    assert_eq!(failure.request_id.as_deref(), Some("req_outer"));

    // 2. response.failed preserves top-level request_id as well as nested response.error.
    let failed = [
        json!({"type":"response.failed","request_id":"req_fail","response":{
            "id":"r2","error":{"code":"insufficient_quota","message":"no credit"}
        }}),
    ];
    let mut dec = Decoder::default();
    let err = crate::decode(&mut dec, events(&failed).as_bytes(), &mut |_, _| Ok(()))
        .err()
        .unwrap();
    assert_eq!(err.name(), Error::PROVIDER_ERROR);
    let failure = dec.provider().expect("provider failure");
    assert_eq!(failure.code.as_deref(), Some("insufficient_quota"));
    assert_eq!(failure.request_id.as_deref(), Some("req_fail"));

    // 3. Unknown auxiliary items and benign metadata enrichments succeed.
    let reasoning_done = json!({"id":"rs_1","type":"reasoning","status":"in_progress","summary":[],"encrypted_content":null});
    let reasoning_final = json!({"id":"rs_1","type":"reasoning","status":"completed","summary":[{"type":"summary_text","text":"thought"}],"encrypted_content":"enc_blob"});
    let aux_item = json!({"id":"ws_1","type":"web_search_call","status":"completed"});
    let msg_done = json!({"id":"m_1","type":"message","role":"assistant","status":"in_progress","content":[{"type":"output_text","text":"hi"}],"annotations":[]});
    let msg_final = json!({"id":"m_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hi"}],"annotations":[{"type":"url_citation"}]});
    let stream_events = [
        json!({"type":"response.created","response":{"id":"r3"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning_done}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"ws_1","type":"web_search_call"}}),
        json!({"type":"response.output_item.done","output_index":1,"item":aux_item}),
        json!({"type":"response.output_item.added","output_index":2,"item":{"id":"m_1","type":"message","role":"assistant","content":[]}}),
        json!({"type":"response.output_item.done","output_index":2,"item":msg_done}),
        json!({"type":"response.completed","response":{"id":"r3","status":"completed","output":[reasoning_final, aux_item, msg_final]}}),
    ];
    let reply = decoder(&events(&stream_events)).unwrap().result().unwrap();
    assert_eq!(reply.message.content.as_deref(), Some("hi"));
}

#[test]
fn incomplete_details_reason_maps_content_filter_and_preserves_detail() {
    let created = json!({"type":"response.created","response":{"id":"r1"}});

    let filter = [
        created.clone(),
        json!({"type":"response.incomplete","response":{
            "id":"r1","status":"incomplete",
            "incomplete_details":{"reason":"content_filter"},
            "usage":{"input_tokens":10,"output_tokens":3}
        }}),
    ];
    let dec = decoder(&events(&filter)).unwrap();
    assert!(dec.terminal());
    assert_eq!(dec.usage().unwrap().prompt_tokens, 10);
    assert_eq!(dec.result().err().unwrap().name(), "ProviderRefusal");

    let max_out = [
        created.clone(),
        json!({"type":"response.incomplete","response":{
            "id":"r1","status":"incomplete",
            "incomplete_details":{"reason":"max_output_tokens"}
        }}),
    ];
    let err = decoder(&events(&max_out)).unwrap().result().err().unwrap();
    assert_eq!(err.name(), Error::INCOMPLETE_RESPONSE);
    assert!(err.facts().contains(&crate::error::Fact::Detail(
        "reason",
        "max_output_tokens".into()
    )));

    let completed_filter = [
        created.clone(),
        json!({"type":"response.completed","response":{
            "id":"r1","status":"completed",
            "incomplete_details":{"reason":"content_filter"}
        }}),
    ];
    assert_eq!(
        decoder(&events(&completed_filter))
            .and_then(|d| d.result())
            .err()
            .unwrap()
            .name(),
        "ProviderRefusal"
    );

    let completed_max = [
        created,
        json!({"type":"response.completed","response":{
            "id":"r1","status":"completed",
            "incomplete_details":{"reason":"max_output_tokens"}
        }}),
    ];
    let err = decoder(&events(&completed_max))
        .and_then(|d| d.result())
        .err()
        .unwrap();
    assert_eq!(err.name(), Error::INCOMPLETE_RESPONSE);
    assert!(err.facts().contains(&crate::error::Fact::Detail(
        "reason",
        "max_output_tokens".into()
    )));
}

#[test]
fn function_call_names_are_recorded_once_whether_in_added_done_or_completed() {
    let stream_events = [
        json!({"type":"response.created","response":{"id":"r1"}}),
        // Name present on added, repeated on done & completed.
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"fc0","type":"function_call","name":"shell"}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"id":"fc0","type":"function_call","call_id":"c0","name":"shell","arguments":"{}","status":"completed"}}),
        // Name absent on added, present on done & completed.
        json!({"type":"response.output_item.added","output_index":1,"item":{"id":"fc1","type":"function_call"}}),
        json!({"type":"response.output_item.done","output_index":1,"item":{"id":"fc1","type":"function_call","call_id":"c1","name":"mcp","arguments":"{}","status":"completed"}}),
        // Unstreamed item appearing only in completed.
        json!({"type":"response.completed","response":{"id":"r1","status":"completed","output":[
            {"id":"fc0","type":"function_call","call_id":"c0","name":"shell","arguments":"{}","status":"completed"},
            {"id":"fc1","type":"function_call","call_id":"c1","name":"mcp","arguments":"{}","status":"completed"},
            {"id":"fc2","type":"function_call","call_id":"c2","name":"agent","arguments":"{}","status":"completed"}
        ]}}),
    ];

    let dec = decoder(&events(&stream_events)).unwrap();
    assert_eq!(dec.out().calls, ["shell", "mcp", "agent"]);
    dec.result().unwrap();
}

#[test]
fn incomplete_reason_trims_whitespace_and_falls_back_to_status() {
    let whitespace_reason = [
        json!({"type": "response.created", "response": {"id": "r1"}}),
        json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "status": "incomplete",
                "incomplete_details": { "reason": "   \t  " },
                "output": []
            }
        }),
    ];
    let err = decoder(&events(&whitespace_reason)).err().unwrap();
    assert_eq!(err.name(), "IncompleteResponse");
    assert!(
        err.report(false).contains("incomplete"),
        "{}",
        err.report(false)
    );

    let padded_filter = [
        json!({"type": "response.created", "response": {"id": "r1"}}),
        json!({
            "type": "response.completed",
            "response": {
                "id": "r1",
                "status": "incomplete",
                "incomplete_details": { "reason": "  content_filter  " },
                "output": []
            }
        }),
    ];
    let err = decoder(&events(&padded_filter)).err().unwrap();
    assert_eq!(err.name(), "ProviderRefusal");
}
