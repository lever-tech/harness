use crate::{
    ChildActivity, Engine, Run,
    host::{Host, Renewal},
    input::{Accepted, Id, Intent},
    model::{self, retryable},
    settings::EngineSettings,
    synthetic::{self, Idle, Reply, SyntheticHost},
    tools::AgentCall,
};
use lh_config::{document::Document, prompts::Prompts, settings::Config};
use lh_core::wire::request::{cache_key, reasoning};
use lh_core::{
    Moment,
    conversation::{AgentAction, Call, Function, Message, Role, Skip, ToolResult},
    error::{Error, Result},
    event::Task,
    policy::{Action, Approval},
    record::{Attempt, Dispatch, Entry, Frame, Outcome, PolicyRecord, Record},
    usage::Usage,
    wire::{Reasoning, Wire},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The settings a profile with `fields` makes, as the scenario tables'
/// binary runner configures it.
fn settings(fields: Value) -> EngineSettings {
    let mut profile = json!({"endpoint":"http://127.0.0.1:1/v1","model":"fixture",
        "allow_http":true,"api_key_command":"printf key"});
    for (field, value) in fields.as_object().unwrap() {
        profile[field] = value.clone();
    }
    let source = lh_testkit::config(profile).to_string();
    let path = std::path::PathBuf::from("/synthetic/config.json");
    let document = Document::new(path.clone(), source, false).unwrap();
    let prompts = Prompts {
        instructions: "instructions".into(),
        compact: "Summarize.".into(),
        ..Prompts::default()
    };
    EngineSettings::of(&Config::parse(&path, &[document], None, |_| Ok(prompts)).unwrap())
}
fn engine() -> Engine {
    Engine::open(settings(json!({})), lh_testkit::sha256, b"session")
}
fn retrying(retry_budget_s: u32) -> Engine {
    let mut engine = engine();
    engine.settings.file.retry_budget_s = retry_budget_s;
    engine
}
fn frame(wire: Wire) -> Frame {
    Frame {
        endpoint: "http://127.0.0.1:1/v1".into(),
        wire,
        model: "fixture".into(),
        effort: None,
        max_tokens: (wire == Wire::AnthropicMessages).then_some(1024),
        instructions: "instructions".into(),
        tools: Vec::new(),
        extra_body: None,
        cache_ttl: None,
    }
}
fn host(replies: Vec<Reply>) -> SyntheticHost {
    host_with_wire(Wire::ChatCompletions, replies)
}
/// A host of `wire` whose log has started a run on a user's "work".
fn host_with_wire(wire: Wire, replies: Vec<Reply>) -> SyntheticHost {
    let mut host = SyntheticHost::new(frame(wire), replies);
    let message = Message::text(Role::User, "work".into());
    host.append(Record::Started {
        inputs: Vec::new(),
        at_ms: 0,
    })
    .unwrap();
    host.append(Record::Message {
        input: None,
        message,
    })
    .unwrap();
    host
}
/// A fresh host whose frame offers the shell tool.
fn shell_host(replies: Vec<Reply>) -> SyntheticHost {
    let mut frame = frame(Wire::ChatCompletions);
    frame.tools = vec![lh_core::conversation::shell_schema("shell", 60, &[], "")];
    SyntheticHost::new(frame, replies)
}
fn raw(raw: String) -> Reply {
    Reply {
        raw: Some(raw),
        ..Reply::text("")
    }
}
fn attempts(host: &SyntheticHost) -> Vec<&Attempt> {
    (host.records.iter())
        .filter_map(|r| match r {
            Record::Attempt(a) => Some(a),
            _ => None,
        })
        .collect()
}
/// Asserts `host` sent one request, ran nothing, recorded no reply, and
/// holds one attempt that failed as `expected`; gives that attempt's usage.
fn once(host: &SyntheticHost, expected: &str) -> Option<Usage> {
    assert_eq!(host.sent.len(), 1, "a final refusal is never retried");
    assert!(host.effects.is_empty() && host.decision_fences.is_empty());
    let replied = |r: &Record| matches!(r, Record::Message { message, .. } if message.role == Role::Assistant);
    assert!(!host.records.iter().any(replied));
    let attempts = attempts(host);
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].error.as_deref(), Some(expected));
    attempts[0].usage
}
/// Calls `engine` on a host of `wire` holding `replies`, which must fail as
/// `expected` after one attempt; gives that attempt's usage.
fn refused(engine: Engine, wire: Wire, replies: Vec<Reply>, expected: &str) -> Option<Usage> {
    let mut host = host_with_wire(wire, replies);
    let error = engine.call(&mut host, &mut Run::default()).unwrap_err();
    assert_eq!(error.name(), expected, "{wire:?}");
    once(&host, expected)
}
fn count(host: &SyntheticHost, matches: impl Fn(&Record) -> bool) -> usize {
    host.records.iter().filter(|r| matches(r)).count()
}
fn result<'a>(host: &'a SyntheticHost, id: &str) -> &'a ToolResult {
    let answers = |m: &Message| m.tool_call_id.as_deref() == Some(id);
    (host.records.iter())
        .find_map(|r| match r {
            Record::Message { message, .. } if answers(message) => message.result.as_ref(),
            _ => None,
        })
        .unwrap()
}
fn tool_answered(host: &SyntheticHost) -> bool {
    let tool =
        |r: &Record| matches!(r, Record::Message { message, .. } if message.role == Role::Tool);
    host.records.iter().any(tool)
}
fn usage(prompt: u64, completion: u64) -> Usage {
    Usage::parse(&json!({"prompt_tokens": prompt, "completion_tokens": completion})).unwrap()
}

/// Every table plays through raw bytes, tools and input in both hosts.
/// The generic JSON facts in each table, not old/new parity, are the oracle.
#[test]
fn synthetic_and_native_hosts_give_the_records_and_effects_of_every_scenario_row() {
    macro_rules! tables {
        ($($name:literal),*) => {
            [$(($name, include_str!(concat!("../../../tests/scenarios/", $name, ".json")))),*]
        };
    }
    let tables = tables!(
        "ask-auto-allow",
        "ask-deny",
        "cancel-mid-stream",
        "child-spawn-and-wait",
        "credential-renewal",
        "error-after-decode-keeps-usage",
        "mcp-call",
        "prompt-done",
        "queued-input",
        "retry-then-success"
    );
    let mut played = Vec::new();
    for (name, source) in tables {
        let table: Value = serde_json::from_str(source).unwrap();
        let wire = table["wire"].as_str().unwrap_or("chat_completions");
        let mut fields = json!({"wire": wire});
        if wire == "anthropic_messages" {
            fields["max_tokens"] = 1024.into();
        }
        let run = synthetic::play(&table, settings(fields), lh_testkit::sha256)
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert_eq!(json!(run.records), table["records"], "{name}");
        if table["keys"].is_array() {
            assert_eq!(json!(run.keys), table["keys"], "{name}");
        }
        assert_eq!(json!(run.keys.len()), table["requests"], "{name}");
        let results = table["results"].as_array();
        for (actual, expected) in run.results.iter().zip(results.into_iter().flatten()) {
            let expected = expected.as_str().unwrap();
            assert!(actual.contains(expected), "{name}: {actual}");
        }
        if let Some(results) = results {
            assert_eq!(run.results.len(), results.len(), "{name}");
        }
        for (file, exists) in table["files"].as_object().into_iter().flatten() {
            let found = json!(run.files.contains_key(file));
            assert_eq!(found, *exists, "{name}: {file}");
        }
        if let Some(usage) = table["usage"].as_u64() {
            assert_eq!(run.usage, usage, "{name}");
        }
        let steps = table["steps"].as_array().unwrap();
        let exit = steps
            .iter()
            .filter_map(|step| step["exit"].as_i64())
            .next_back();
        assert_eq!(Some(run.exit as i64), exit, "{name}");
        if name == "ask-deny" {
            assert!(run.effects.is_empty());
            assert_eq!(run.discoveries, 0);
        }
        if name == "mcp-call" {
            assert_eq!(run.discoveries, 1);
        }
        played.push(name);
    }
    assert_eq!(played.len(), 10, "no scenario is silently skipped");
}

#[test]
fn semantic_reply_errors_keep_framed_usage_but_incomplete_streams_do_not() {
    for (finish, terminal, expected) in [
        ("stop", true, Error::EMPTY_RESPONSE),
        ("tool_calls", true, "InconsistentFinish"),
        ("stop", false, "IncompleteStream"),
    ] {
        let mut bytes = lh_testkit::events(&[
            json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]}),
            json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":2,
                "total_tokens":9,"cost":0.25}}),
        ]);
        if terminal {
            bytes.push_str("data: [DONE]\n\n");
        }
        let wire = Wire::ChatCompletions;
        let usage = refused(retrying(0), wire, vec![raw(bytes)], expected);
        let usage = usage.map(|u| (u.prompt_tokens, u.completion_tokens, u.cost_usd));
        let trusted = terminal.then_some((7, 2, Some(0.25)));
        assert_eq!(
            usage, trusted,
            "only trustworthy terminal accounting survives {expected}"
        );
    }
}

const CUT: &str = "IncompleteResponse";
pub(crate) const SEMANTIC_ENDS: &[(Wire, &str, &str)] = &[
    (Wire::ChatCompletions, "length", CUT),
    (Wire::ChatCompletions, "content_filter", CUT),
    (Wire::OpenaiResponses, "max_output_tokens", CUT),
    (Wire::AnthropicMessages, "max_tokens", CUT),
    (Wire::AnthropicMessages, "pause_turn", CUT),
    (
        Wire::AnthropicMessages,
        "model_context_window_exceeded",
        CUT,
    ),
    (Wire::AnthropicMessages, "refusal", "ProviderRefusal"),
];

/// Real wire bytes, split before the actual terminator so engine and reader
/// failure regressions share the same capped reply, usage and rejected tool.
pub(crate) fn capped_reply(wire: Wire, reason: &str) -> (String, String) {
    let arguments = r#"{"command":"must-not-run"}"#;
    match wire {
        Wire::ChatCompletions => (
            lh_testkit::events(&[
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,
                    "id":"capped","type":"function","function":{"name":"shell",
                    "arguments":arguments}}]},"finish_reason":reason}]}),
                json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":2,
                    "total_tokens":9,"cost":0.25}}),
            ]),
            "data: [DONE]\n\n".into(),
        ),
        Wire::OpenaiResponses => {
            let item = json!({"id":"item","type":"function_call","status":"completed",
                "call_id":"capped","name":"shell","arguments":arguments});
            (
                lh_testkit::events(&[
                    json!({"type":"response.created","response":{"id":"r"}}),
                    json!({"type":"response.output_item.added","output_index":0,"item":item}),
                    json!({"type":"response.output_item.done","output_index":0,"item":item}),
                ]),
                lh_testkit::events(&[json!({"type":"response.incomplete","response":{"id":"r",
                        "status":"incomplete","incomplete_details":{"reason":reason},
                        "usage":{"input_tokens":7,"output_tokens":2,"cost":0.25}}})]),
            )
        }
        Wire::AnthropicMessages => (
            lh_testkit::events(&[
                json!({"type":"message_start","message":{"id":"m",
                    "usage":{"input_tokens":7,"output_tokens":0}}}),
                json!({"type":"content_block_start","index":0,
                    "content_block":{"type":"tool_use","id":"capped","name":"shell","input":{}}}),
                json!({"type":"content_block_delta","index":0,
                    "delta":{"type":"input_json_delta","partial_json":arguments}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":reason},
                    "usage":{"output_tokens":2}}),
            ]),
            lh_testkit::events(&[json!({"type":"message_stop"})]),
        ),
    }
}

/// A valid tool reply, split before termination, for the positive retry and
/// framing controls. It shares the real wire bytes with the rejection cases.
pub(crate) fn normal_tool_reply(wire: Wire) -> (String, String) {
    let reason = match wire {
        Wire::ChatCompletions => "tool_calls",
        Wire::OpenaiResponses => "completed",
        Wire::AnthropicMessages => "tool_use",
    };
    let (prefix, terminal) = capped_reply(wire, reason);
    let terminal = if wire == Wire::OpenaiResponses {
        lh_testkit::events(&[json!({"type":"response.completed","response":{
            "id":"r","status":"completed",
            "usage":{"input_tokens":7,"output_tokens":2,"cost":0.25}}})])
    } else {
        terminal
    };
    (prefix, terminal)
}
/// An event that may not come after a reply of `wire` has finished.
fn late(wire: Wire) -> String {
    lh_testkit::events(&[match wire {
        Wire::ChatCompletions => json!({"choices":[{"index":0,"delta":{"content":"late"}}]}),
        Wire::OpenaiResponses => json!({"type":"response.created","response":{"id":"r"}}),
        Wire::AnthropicMessages => json!({"type":"content_block_start","index":1,
            "content_block":{"type":"text","text":"late"}}),
    }])
}

#[test]
fn semantic_caps_keep_terminal_usage_without_retrying_or_admitting_tools() {
    for &(wire, reason, expected) in SEMANTIC_ENDS {
        let (prefix, terminal) = capped_reply(wire, reason);
        let replies = vec![raw(prefix + &terminal + " \r\n")];
        let settings = settings(json!({"wire":wire,"max_tokens":1024}));
        let mut engine = Engine::open(settings, lh_testkit::sha256, b"session");
        engine.settings.file.retry_budget_s = 3;
        let usage = refused(engine, wire, replies, expected);
        let usage = usage.expect("fully framed billed rejection");
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (7, 2));
        assert_eq!(
            usage.cost_usd,
            (wire != Wire::AnthropicMessages).then_some(0.25)
        );
    }
}

#[test]
fn observed_semantic_rejections_stay_final_when_terminal_accounting_fails() {
    for &(wire, reason, expected) in SEMANTIC_ENDS {
        let (prefix, terminal) = capped_reply(wire, reason);
        let mut bodies = vec![prefix.clone() + &terminal + "data: {}\n\n"];
        if wire != Wire::OpenaiResponses {
            // Responses' semantic rejection is the terminal event itself;
            // without it no rejection has yet been observed.
            bodies.push(prefix.clone());
            bodies.push(prefix.clone() + terminal.trim_end_matches('\n'));
            bodies.push(prefix + &late(wire) + &terminal);
        }
        for bytes in bodies {
            let replies = vec![raw(bytes), Reply::text("must not retry")];
            let usage = refused(retrying(3), wire, replies, expected);
            assert!(usage.is_none(), "{wire:?}: no full framing");
        }
    }
}

#[test]
fn framing_failures_without_semantic_rejection_never_trust_usage() {
    for wire in Wire::ALL {
        let (prefix, terminal) = normal_tool_reply(wire);
        for (bytes, expected) in [
            (prefix.clone(), "IncompleteStream"),
            (
                prefix.clone() + terminal.trim_end_matches('\n'),
                "IncompleteStream",
            ),
            (prefix.clone() + &terminal + "data: {}\n\n", "InvalidStream"),
            (prefix.clone() + &late(wire) + &terminal, "InvalidStream"),
        ] {
            let usage = refused(retrying(0), wire, vec![raw(bytes)], expected);
            assert!(usage.is_none(), "{wire:?}: {expected}");
        }
    }
}

#[test]
fn cancelled_prefixes_followed_by_a_user_have_exact_continuations_without_opaque_state() {
    for wire in Wire::ALL {
        let mut host = host_with_wire(wire, vec![Reply::text("answer")]);
        let initial = lh_core::wire::request::body(
            &frame(wire),
            &host.history().messages,
            &mut Default::default(),
            engine().cache_key(),
            lh_testkit::sha256,
            false,
        )
        .unwrap();
        let mut expected: Value = serde_json::from_slice(&initial.bytes).unwrap();
        assert!(
            model::record_shown(&mut host, wire, "partial".into(), "thought".into(), true).unwrap()
        );
        host.append(Record::Message {
            input: None,
            message: Message::text(Role::User, "continue".into()),
        })
        .unwrap();
        let field = if wire == Wire::OpenaiResponses {
            "input"
        } else {
            "messages"
        };
        let additions = match wire {
            Wire::ChatCompletions => vec![
                json!({"role":"assistant","content":"partial","reasoning":"thought"}),
                json!({"role":"user","content":"continue"}),
            ],
            Wire::OpenaiResponses => vec![
                json!({"type":"message","role":"assistant","content":"partial"}),
                json!({"type":"message","role":"user","content":"continue"}),
            ],
            Wire::AnthropicMessages => vec![
                json!({"role":"assistant","content":[{"type":"text","text":"partial"}]}),
                json!({"role":"user","content":[{"type":"text","text":"continue"}]}),
            ],
        };
        expected[field].as_array_mut().unwrap().extend(additions);
        engine().call(&mut host, &mut Run::default()).unwrap();
        let actual: Value = serde_json::from_slice(&host.sent[0].body).unwrap();
        assert_eq!(actual, expected, "{wire:?}");
    }
}

#[test]
fn interrupted_prefixes_have_an_exact_sendable_disposition_on_each_wire() {
    for wire in Wire::ALL {
        let values = match wire {
            Wire::ChatCompletions => vec![
                json!({"choices":[{"index":0,"delta":{"content":"partial", "reasoning_content":"thought"}}]}),
            ],
            Wire::OpenaiResponses => vec![
                json!({"type":"response.created","response":{"id":"r"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"id":"m","type":"message"}}),
                json!({"type":"response.output_text.delta","output_index":0,"item_id":"m","delta":"partial"}),
            ],
            Wire::AnthropicMessages => vec![
                json!({"type":"message_start","message":{"id":"m"}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
            ],
        };
        let mut host = host_with_wire(
            wire,
            vec![raw(lh_testkit::events(&values)), Reply::text("answer")],
        );
        retrying(1).call(&mut host, &mut Run::default()).unwrap();
        assert_eq!(host.sent.len(), 2);
        let mut expected: Value = serde_json::from_slice(&host.sent[0].body).unwrap();
        match wire {
            Wire::ChatCompletions => expected["messages"]
                .as_array_mut()
                .unwrap()
                .push(json!({"role":"assistant","content":"partial","reasoning":"thought"})),
            Wire::OpenaiResponses => expected["input"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type":"message","role":"assistant","content":"partial"})),
            Wire::AnthropicMessages => {}
        }
        let actual: Value = serde_json::from_slice(&host.sent[1].body).unwrap();
        assert_eq!(actual, expected, "{wire:?}");
        assert!(host.history().transcript.pending().is_empty());
        assert!(
            host.history()
                .messages
                .iter()
                .all(|message| message.provider_state.is_none())
        );
    }
}

#[test]
fn an_incomplete_stream_without_semantic_rejection_still_retries() {
    for wire in Wire::ALL {
        let (prefix, _) = normal_tool_reply(wire);
        let mut host = host_with_wire(wire, vec![raw(prefix), Reply::text("answer")]);
        let result = retrying(1).call(&mut host, &mut Run::default()).unwrap();
        assert_eq!(result.message.content.as_deref(), Some("answer"));
        assert_eq!(
            host.sent.len(),
            2,
            "ordinary incomplete streams remain retryable"
        );
        assert!(host.effects.is_empty());
        let attempts = attempts(&host);
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].error.as_deref(), Some("IncompleteStream"));
        assert!(attempts[0].usage.is_none());
        assert!(attempts[1].error.is_none());
    }
}

#[test]
fn malformed_finish_reasons_keep_their_errors_without_trusted_accounting() {
    for (wire, reason, expected) in [
        (Wire::ChatCompletions, "", "IncompleteResponse"),
        (Wire::AnthropicMessages, "", "IncompleteResponse"),
        (Wire::AnthropicMessages, "stop_sequence", "InvalidStream"),
    ] {
        let (prefix, terminal) = capped_reply(wire, reason);
        assert!(refused(retrying(0), wire, vec![raw(prefix + &terminal)], expected).is_none());
    }
}

#[test]
fn an_incomplete_responses_end_still_validates_identity_status_and_usage() {
    let wire = Wire::OpenaiResponses;
    let (prefix, terminal) = capped_reply(wire, "max_output_tokens");
    let changed = |from: &str, to: &str| prefix.clone() + &terminal.replace(from, to);
    for (bytes, expected) in [
        (terminal.clone(), "InvalidStream"),
        (
            changed("\"id\":\"r\"", "\"id\":\"other\""),
            "ConflictingResponse",
        ),
        (
            changed("\"status\":\"incomplete\"", "\"status\":\"completed\""),
            "InvalidStream",
        ),
        (
            changed("\"input_tokens\":7", "\"input_tokens\":\"bad\""),
            "InvalidUsage",
        ),
    ] {
        assert!(refused(retrying(0), wire, vec![raw(bytes)], expected).is_none());
    }
}

#[test]
fn retrying_an_empty_reply_records_each_attempts_known_usage_once() {
    let empty = lh_testkit::events(&[
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":2,"total_tokens":9}}),
    ]) + "data: [DONE]\n\n";
    let answer = Reply {
        usage: Some(usage(4, 1)),
        ..Reply::text("answer")
    };
    let mut host = host(vec![raw(empty), answer]);
    let reply = engine().call(&mut host, &mut Run::default()).unwrap();
    assert_eq!(reply.message.content.as_deref(), Some("answer"));
    assert_eq!(host.sent.len(), 2);
    let bodies = (&host.sent[0].body, &host.sent[1].body);
    assert_eq!(bodies.0, bodies.1, "no fabricated empty assistant prefix");
    let attempts = attempts(&host);
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].error.as_deref(), Some(Error::EMPTY_RESPONSE));
    assert!(attempts[1].error.is_none());
    let usage: Vec<_> = (attempts.iter())
        .map(|attempt| attempt.usage.expect("complete terminal accounting"))
        .map(|usage| (usage.prompt_tokens, usage.completion_tokens))
        .collect();
    assert_eq!(
        usage,
        [(7, 2), (4, 1)],
        "both billed requests remain distinct durable attempts"
    );
}

#[test]
fn a_late_success_after_a_cancel_keeps_its_usage() {
    let usage = usage(7, 2);
    let mut host = host(vec![Reply {
        usage: Some(usage),
        stop: true,
        ..Reply::text("late")
    }]);
    let error = engine().call(&mut host, &mut Run::default()).unwrap_err();
    assert_eq!(error.name(), Error::CANCELLED);
    let attempts = attempts(&host);
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].error.as_deref(), Some(Error::CANCELLED));
    assert_eq!(attempts[0].usage, Some(usage));
}

#[test]
fn a_cancel_with_shown_text_never_rebuilds_the_body() {
    let mut host = host(vec![Reply {
        stop: true,
        ..Reply::text("late")
    }]);
    host.fail_media_at = Some(2);
    let mut run = Run::default();
    let error = engine().call(&mut host, &mut run).unwrap_err();
    assert_eq!(error.name(), Error::CANCELLED);
    assert_eq!(host.sent.len(), 1);
    assert!(!run.request_failed);
    assert!(
        host.records.iter().any(|record| matches!(
            record,
            Record::Message { message, .. }
                if message.content.as_deref() == Some("late")
        )),
        "a cancelled reply keeps its shown text"
    );
}

#[test]
fn a_last_retry_with_shown_text_keeps_its_own_error() {
    let bytes = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"}}]}\n\n";
    let mut host = host(vec![raw(bytes.into())]);
    host.fail_media_at = Some(2);
    let mut run = Run::default();
    let error = retrying(0).call(&mut host, &mut run).unwrap_err();
    assert_eq!(error.name(), "IncompleteStream");
    assert_eq!(host.sent.len(), 1);
    assert!(run.request_failed);
}

#[test]
fn affinity_holds_within_a_run_and_is_absent_at_a_new_runs_first_request() {
    let engine = engine();
    let token = |t: &str| Reply {
        affinity: Some(t.into()),
        ..Reply::text("ok")
    };
    let mut host = host(vec![token("first"), token("second"), Reply::text("ok")]);
    let mut run = Run::default();
    engine.call(&mut host, &mut run).unwrap();
    engine.call(&mut host, &mut run).unwrap();
    assert_eq!(run.affinity(), Some("first"), "the first value wins");
    engine.call(&mut host, &mut Run::default()).unwrap();
    let sent: Vec<_> = host.sent.iter().map(|s| s.affinity.as_deref()).collect();
    assert_eq!(sent, [None, Some("first"), None]);
}

#[test]
fn a_renewal_clears_affinity_and_the_refused_key_again_fails_at_once() {
    let engine = engine();
    let refused = || Reply {
        affinity: Some("routed".into()),
        ..Reply::status(401)
    };
    let mut host = self::host(vec![refused(), Reply::text("ok")]);
    engine.call(&mut host, &mut Run::default()).unwrap();
    let sent: Vec<_> = host
        .sent
        .iter()
        .map(|s| (s.key, s.affinity.as_deref()))
        .collect();
    assert_eq!(
        sent,
        [(0, None), (1, None)],
        "renewed: the token is dropped"
    );

    let mut host = self::host(vec![refused(), Reply::text("never sent")]);
    host.renewals.push_back(Renewal::Same);
    let mut run = Run::default();
    let error = engine.call(&mut host, &mut run).unwrap_err();
    assert_eq!(error.name(), "KeyRejected");
    assert_eq!(host.sent.len(), 1, "no second request with the refused key");
    assert_eq!(run.affinity(), None, "cleared on the same key too");
}

#[test]
fn retry_budget_rides_out_minutes_honors_retry_after_and_accounts_for_request_time() {
    let mut host = host(vec![
        Reply {
            retry_after: Some(120),
            ..Reply::status(503)
        },
        Reply::text("ok"),
    ]);
    engine().call(&mut host, &mut Run::default()).unwrap();
    assert_eq!(attempts(&host)[0].retry_ms, Some(120_000));
    assert!(host.now().millis() >= 120_000);
    let mut host = self::host(vec![Reply {
        retry_after: Some(301),
        ..Reply::status(503)
    }]);
    assert!(engine().call(&mut host, &mut Run::default()).is_err());
    assert_eq!(host.sent.len(), 1);
    assert!(attempts(&host)[0].retry_ms.is_none());
    let mut host = self::host(vec![Reply {
        elapsed_ms: 300_000,
        ..Reply::status(503)
    }]);
    assert!(engine().call(&mut host, &mut Run::default()).is_err());
    assert_eq!(host.sent.len(), 1);
}

#[test]
fn retry_budget_is_finite_and_wait_cancellation_does_not_advance_the_clock() {
    let mut host = host(vec![Reply::status(503); 64]);
    assert!(engine().call(&mut host, &mut Run::default()).is_err());
    assert!(host.now().millis() < 300_000);
    assert!((5..64).contains(&host.sent.len()));
    assert!(attempts(&host).last().unwrap().retry_ms.is_none());
    let mut host = self::host(vec![Reply::status(503)]);
    host.cancel_retry = true;
    let error = engine().call(&mut host, &mut Run::default()).unwrap_err();
    assert_eq!(error.name(), Error::CANCELLED);
    assert_eq!(host.sent.len(), 1);
    assert_eq!(host.now().millis(), 1);
    for attempt in [0, 1, 4, 8, u32::MAX] {
        for seed in [0, 1, 128, u64::MAX] {
            let wait = model::jittered(attempt, seed);
            assert!(wait >= std::time::Duration::from_millis(500));
            assert!(wait < std::time::Duration::from_secs(60));
        }
    }
}

#[test]
fn permanent_provider_errors_fail_once_with_their_type_code_and_message() {
    let raw = lh_testkit::events(&[json!({"error":{"type":"invalid_request_error",
        "code":"bad_model", "message":"this model is unavailable to the account"}})]);
    let mut host = host(vec![self::raw(raw)]);
    let error = engine().call(&mut host, &mut Run::default()).unwrap_err();
    assert_eq!(host.sent.len(), 1);
    let diagnostics: Vec<_> = host
        .records
        .iter()
        .filter_map(|record| match record {
            Record::Diagnostic(diagnostic) => Some(diagnostic),
            _ => None,
        })
        .collect();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(
        diagnostics[0].recovery,
        lh_core::diagnostic::Recovery::Permanent
    );
    assert!(error.to_string().contains("bad_model"));
    assert!(error.to_string().contains("this model is unavailable"));
}

#[test]
fn a_retry_waits_its_backoff_on_the_hosts_clock() {
    let mut host = host(vec![Reply::status(503), Reply::text("ok")]);
    engine().call(&mut host, &mut Run::default()).unwrap();
    assert!((500..1000).contains(&attempts(&host)[0].retry_ms.unwrap()));
    assert!(host.now().millis() >= 500);
}

#[test]
fn the_cache_key_is_stable_and_hides_the_session() {
    let session = b"/home/user/private-project/session-001";
    let value = cache_key(lh_testkit::sha256, session);
    assert_eq!(value.len(), 43);
    assert!(!value.contains("private-project"));
    assert_eq!(cache_key(lh_testkit::sha256, session), value);
    assert_ne!(cache_key(lh_testkit::sha256, b"/other"), value);
}

#[test]
fn the_backend_decides_the_reasoning_field() {
    for (endpoint, expected) in [
        (
            "https://opencode.ai/zen/go/v1/chat/completions",
            Reasoning::Content,
        ),
        (
            "https://openrouter.ai/api/v1/chat/completions",
            Reasoning::Text,
        ),
        ("http://127.0.0.1:8080/v1/chat/completions", Reasoning::Text),
        (
            "http://opencode.ai/zen/go/v1/chat/completions",
            Reasoning::Text,
        ),
        ("https://opencode.ai.example.com/v1", Reasoning::Text),
    ] {
        let host = lh_core::wire::request::backend_host(endpoint);
        assert_eq!(reasoning(host.as_deref()), expected, "{endpoint}");
    }
}

/// tests/faults.rs drives the rest of the retry rules through a provider
/// that fails at random; these faults it cannot cause.
#[test]
fn faults_a_loopback_peer_cannot_cause_are_classified() {
    for (name, expected) in [
        ("LookupFailed", true),
        ("ConnectFailed", true),
        ("UntrustedCertificate", false),
        ("DuplicateToolCall", false),
        ("UnsupportedResponse", false),
        ("Cancelled", false),
    ] {
        assert_eq!(retryable(&Error::new(name), 0), expected, "{name}");
    }
}

fn serving(fields: Value, replies: Vec<Reply>) -> (Engine, SyntheticHost) {
    let settings = settings(fields);
    let frame = Frame {
        endpoint: settings.profile.endpoint.clone(),
        wire: settings.profile.wire,
        model: settings.profile.model.clone(),
        max_tokens: None,
        ..frame(Wire::ChatCompletions)
    };
    (
        Engine::open(settings, lh_testkit::sha256, b"session"),
        SyntheticHost::new(frame, replies),
    )
}
fn accepted(id: u64, text: &str) -> Accepted {
    let id = Id {
        client: "0000000000000001".into(),
        id,
    };
    Accepted {
        id,
        text: text.into(),
    }
}
fn idle(input: Accepted, intent: Intent) -> Idle {
    Idle {
        inputs: vec![input],
        intent,
        ..Default::default()
    }
}
/// Serves a prompt of `text` as the first accepted input.
fn serve(engine: &mut Engine, host: &mut SyntheticHost, text: &str, id: u64) -> Result<Outcome> {
    engine.serve(host, Task::Prompt(text.into()), Some(accepted(id, text)))
}
#[test]
fn forced_followup_checks_context_and_duplicate_text_keeps_its_identity() {
    use lh_core::event::Event;
    let usage = usage(700, 2);
    let late = Reply {
        usage: Some(usage),
        stop: true,
        ..Reply::text("interrupted")
    };
    let full = Reply {
        usage: Some(usage),
        ..Reply::text("first follow-up")
    };
    let replies = vec![
        late,
        Reply::text("first checkpoint"),
        full,
        Reply::text("second checkpoint"),
        Reply::text("second follow-up"),
    ];
    let (mut engine, mut host) = serving(json!({"compact_threshold": 500}), replies);
    host.idle
        .push_back(idle(accepted(2, "same"), Intent::Force));
    host.idle.push_back(idle(accepted(3, "same"), Intent::Run));
    assert_eq!(
        serve(&mut engine, &mut host, "same", 1),
        Ok(Outcome::Completed)
    );
    let ids = [1, 2, 3].map(|id| accepted(id, "same").id);
    assert_eq!(host.delivered, ids);
    assert_eq!(host.sent.len(), 5);
    let (mut open, mut compacted, mut runs) = (false, Vec::new(), 0);
    for record in &host.records {
        match record {
            Record::Started { .. } => {
                assert!(!open, "follow-up cannot precede durable Done");
                open = true;
                runs += 1;
            }
            Record::Done { .. } => {
                assert!(open);
                open = false;
            }
            Record::Edit {
                kind: lh_core::record::EditKind::Compaction,
                ..
            } => compacted.push(runs),
            _ => {}
        }
    }
    assert!(!open);
    assert_eq!(runs, 3);
    assert_eq!(compacted, [2, 3], "force never bypasses context safety");
    let compacting = host
        .events
        .iter()
        .filter(|e| matches!(e, Event::Compacting));
    assert_eq!(compacting.count(), 2);
    assert!(!host.history().open);
}
#[test]
fn stop_and_failed_done_cannot_start_the_offered_followup() {
    for (failed, intent) in [
        (false, Intent::Stop),
        (true, Intent::Run),
        (true, Intent::Force),
    ] {
        let replies = vec![Reply::text("done"), Reply::text("never requested")];
        let (mut engine, mut host) = serving(json!({}), replies);
        host.fail_done = failed;
        host.idle
            .push_back(idle(accepted(2, "not delivered"), intent));
        serve(&mut engine, &mut host, "first", 1).unwrap();
        assert_eq!(host.sent.len(), 1);
        assert_eq!(host.delivered, [accepted(1, "first").id]);
        assert_eq!(count(&host, |r| matches!(r, Record::Started { .. })), 1);
        let done = count(&host, |r| matches!(r, Record::Done { .. }));
        assert_eq!(done, usize::from(!failed));
        assert_eq!(host.failed(), failed);
    }
}
/// Settings whose policy asks before every shell command.
fn asking() -> EngineSettings {
    let mut cfg = settings(json!({}));
    cfg.file.policy = serde_json::from_value(json!({"shell":"ask"})).unwrap();
    cfg
}
/// A reply that calls the shell with each of `commands`, as `(id, command)`.
fn calls(commands: &[(&str, &str)]) -> Reply {
    let calls = commands.iter().enumerate();
    let calls: Vec<_> = calls
        .map(|(n, (id, cmd))| lh_testkit::call(n, id, cmd))
        .collect();
    raw(lh_testkit::chat(Some(json!(calls))))
}
const TWO: &[(&str, &str)] = &[("one", "touch effect"), ("two", "printf x >> counter")];
#[test]
fn unanswered_second_approval_prevents_even_the_first_allowed_effect() {
    let mut host = shell_host(vec![calls(TWO)]);
    host.approvals.push_back(Approval::AllowOnce);
    let mut engine = Engine::open(asking(), lh_testkit::sha256, b"batch");
    let outcome = serve(&mut engine, &mut host, "work", 1);
    assert_eq!(outcome, Ok(Outcome::ApprovalRequired));
    assert_eq!(host.questions, ["one", "two"]);
    assert!(host.effects.is_empty());
    let skipped: Vec<_> = (host.records.iter())
        .filter_map(|r| match r {
            Record::Message { message, .. } => message.result.as_ref().and_then(|r| r.reason),
            _ => None,
        })
        .collect();
    assert_eq!(skipped, [Skip::NotRun, Skip::ApprovalRequired]);
}

#[test]
fn synthetic_manual_approvals_are_per_call_and_allow_once_is_never_reused() {
    let again = calls(&[("again", "touch effect")]);
    let mut host = shell_host(vec![calls(TWO), Reply::text("done"), again]);
    host.approvals.extend([Approval::AllowOnce, Approval::Deny]);
    let mut engine = Engine::open(asking(), lh_testkit::sha256, b"approvals");
    assert_eq!(
        serve(&mut engine, &mut host, "work", 1),
        Ok(Outcome::Completed)
    );
    let approvals: Vec<_> = (host.records.iter())
        .filter_map(|r| match r {
            Record::Policy(policy) => policy.approval,
            _ => None,
        })
        .collect();
    assert_eq!(approvals, [Approval::AllowOnce, Approval::Deny]);
    assert_eq!(host.effects, ["shell:touch effect"]);
    assert!(host.files.contains_key("effect"));
    assert!(!host.files.contains_key("counter"));
    let outcome = serve(&mut engine, &mut host, "again", 2);
    assert_eq!(outcome, Ok(Outcome::ApprovalRequired));
    assert_eq!(
        host.effects.len(),
        1,
        "the previous grant authorized only one call"
    );
    assert_eq!(host.questions, ["one", "two", "again"]);
}

#[test]
fn synthetic_a_denied_list_or_describe_never_discovers_the_server() {
    // A list carries the server's own text, so a rule can reach it: before
    // this, only calls were decided and a denied server still listed.
    let calls = json!([
        {"index":0,"id":"list","type":"function","function":{
            "name":"mcp", "arguments":json!({"server":"fake"}).to_string()}},
        {"index":1,"id":"describe","type":"function","function":{
            "name":"mcp", "arguments":json!({"server":"fake","tool":"echo"}).to_string()}},
    ]);
    let raw = lh_testkit::events(&[
        json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
    ]) + "data: [DONE]\n\n";
    let table = json!({"mcp":true,"config":{"policy":{"mcp":"deny"}},"replies":[{"raw":raw},{}],"steps":[{"run":"work","exit":0}]});
    let played = synthetic::play(&table, settings(json!({})), lh_testkit::sha256).unwrap();
    assert_eq!(played.exit, 0);
    assert_eq!(played.discoveries, 0);
    assert!(played.effects.is_empty());
    assert!(played.results[0].contains("denied by policy"));
    assert!(played.results[1].contains("denied by policy"));
}

#[test]
fn synthetic_denied_mcp_never_discovers_or_runs_the_server() {
    let calls = json!([{"index":0,"id":"denied","type":"function","function":{
        "name":"mcp", "arguments":json!({"server":"fake","tool":"echo","arguments":{"marker":"never"}}).to_string()
    }}]);
    let raw = lh_testkit::events(&[
        json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
    ]) + "data: [DONE]\n\n";
    let table = json!({"mcp":true,"config":{"policy":{"mcp":"deny"}},"replies":[{"raw":raw},{}],"steps":[{"run":"work","exit":0}]});
    let played = synthetic::play(&table, settings(json!({})), lh_testkit::sha256).unwrap();
    assert_eq!(played.exit, 0);
    assert_eq!(played.keys.len(), 2);
    assert_eq!(played.discoveries, 0);
    assert!(played.effects.is_empty());
    assert!(played.results[0].contains("denied by policy"));
}

fn policies(records: &[Record]) -> Vec<Option<Action>> {
    (records.iter())
        .filter_map(|r| match r {
            Record::Policy(p) => Some(p.decision),
            _ => None,
        })
        .collect()
}
/// Settings that allow every call on their own.
fn auto() -> EngineSettings {
    let mut cfg = settings(json!({}));
    cfg.auto = true;
    cfg
}
/// Independent persistence oracle: all immutable decisions, one fence, then
/// effects/results. Readiness still observes the preceding call's saved output.
#[test]
fn one_batch_fence_precedes_effects_and_late_readiness_keeps_original_allows() {
    for late_invalid in [false, true] {
        let first = json!({"index":0,"id":"one","type":"function","function":{"name":"shell","arguments":r#"{"command":"touch effect","store":"saved"}"#}});
        let second = json!({"index":1,"id":"two","type":"function","function":{"name":"shell","arguments":r#"{"command":"printf x >> counter","load":"saved"}"#}});
        let batch = raw(lh_testkit::chat(Some(json!([first, second]))));
        let mut host = shell_host(vec![batch, Reply::text("done")]);
        if late_invalid {
            host.unavailable
                .insert("two".into(), "late readiness changed".into());
        }
        let mut engine = Engine::open(auto(), lh_testkit::sha256, b"batch-fence");
        assert_eq!(
            serve(&mut engine, &mut host, "work", 1),
            Ok(Outcome::Completed)
        );
        assert_eq!(host.decision_fences.len(), 1);
        let (fence, effects) = host.decision_fences[0];
        assert_eq!(effects, 0);
        let allow = Some(Action::Allow);
        assert_eq!(policies(&host.records[..fence]), [allow, allow]);
        let answered =
            |r: &Record| matches!(r, Record::Message { message, .. } if message.result.is_some());
        assert!(!host.records[..fence].iter().any(answered));
        assert_eq!(host.effects.len(), if late_invalid { 1 } else { 2 });
        assert_eq!(
            result(&host, "two").reason,
            late_invalid.then_some(Skip::Invalid)
        );
        let artifact = host.history().call_artifact("two");
        assert_eq!(artifact, None, "resolved expectation retired");
    }
}

#[test]
fn an_early_failure_keeps_later_allows_but_never_runs_them() {
    let batch = [
        ("fail", "unsupported fixture effect"),
        ("later", "printf x >> counter"),
    ];
    let mut host = shell_host(vec![calls(&batch)]);
    let mut engine = Engine::open(auto(), lh_testkit::sha256, b"batch-failure");
    let error = serve(&mut engine, &mut host, "work", 1).unwrap_err();
    assert_eq!(error.name(), "UnscriptedTool");
    assert_eq!(host.decision_fences.len(), 1);
    assert_eq!(host.effects, ["shell:unsupported fixture effect"]);
    assert_eq!(
        policies(&host.records),
        [Some(Action::Allow), Some(Action::Allow)]
    );
    let later = result(&host, "later");
    assert_eq!(later.reason, Some(Skip::NotRun));
    assert!(later.artifact.is_none());
}

#[test]
fn a_faulted_journal_never_promotes_a_flush_only_identity_into_a_retry_receipt() {
    use crate::admission;
    let (_, mut host) = serving(json!({}), Vec::new());
    let command = admission::Command {
        route: 1,
        key: accepted(1, "").id,
        text: "not yet durable".into(),
        origin: lh_core::record::InputOrigin::View,
        at_ms: 0,
    };
    host.append(Record::Started {
        at_ms: 0,
        inputs: Vec::new(),
    })
    .unwrap();
    assert_eq!(admission::accept(&mut host, &command, true).unwrap(), 1);
    host.fail_done = true;
    assert!(
        host.append(Record::done(&Ok(Outcome::Completed), 0))
            .is_err()
    );
    let records = host.records.len();
    let error = admission::accept(&mut host, &command, false).unwrap_err();
    assert_eq!(error.name(), "LogFailed");
    assert_eq!(host.records.len(), records);
    assert!(host.sent.is_empty());
    assert!(host.effects.is_empty());
}

fn names(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}
#[test]
fn child_wait_uses_entry_running_set_and_does_not_stop_other_work() {
    let wait = crate::ChildWait::new(names(&["B", "C"]));
    assert!(!wait.ready(&names(&["B", "C"])));
    assert_eq!(wait.finished(&names(&["C"])).as_deref(), Some("B"));
    assert!(wait.ready(&names(&["C"])));
    assert!(wait.ready(&BTreeSet::new()));
    assert!(crate::ChildWait::new(BTreeSet::new()).ready(&names(&["later"])));
}
#[test]
fn child_validation_is_portable_exact_case_profile_bound_and_checks_live_capacity() {
    use lh_core::{conversation::AgentArguments, record::Child};
    let mut cfg = settings(json!({}));
    cfg.profile.agents = vec!["allowed".into(), "other".into()];
    let child = Child {
        profile: "allowed".into(),
        sent: 1,
    };
    let children = BTreeMap::from([("Worker".into(), child)]);
    let resolve = |name: &str, profile: Option<&str>, live: &[&str]| {
        let (name, prompt) = (name.into(), "work".into());
        let profile = profile.map(str::to_owned);
        let action = AgentAction::Send {
            name,
            profile,
            prompt,
            load: None,
        };
        let arguments = AgentArguments {
            action,
            store: None,
        };
        let none = BTreeSet::new();
        crate::resolve_agent(
            &cfg.profile,
            &children,
            &names(live),
            &none,
            "call",
            &arguments,
        )
    };
    for (name, profile, live, error) in [
        ("worker", Some("allowed"), &[][..], "only in case"),
        ("Worker", Some("other"), &[], "leave profile out"),
        ("Worker", None, &["Worker"], "still on its last"),
        ("new", None, &[], "give its profile"),
        ("new", Some("forbidden"), &[], "cannot be started"),
    ] {
        assert!(
            resolve(name, profile, live).unwrap_err().contains(error),
            "{error}"
        );
    }
    let call = resolve("Worker", None, &[]).unwrap();
    assert_eq!(call.profile(), Some("allowed"));
}

fn running(names: &[&str]) -> ChildActivity {
    ChildActivity {
        running: self::names(names),
        ..Default::default()
    }
}
fn wait(names: &[&str], timeout: Option<u32>) -> AgentAction {
    AgentAction::Wait {
        names: names.iter().map(|n| n.to_string()).collect(),
        timeout,
    }
}
fn stop(name: &str) -> AgentAction {
    AgentAction::Stop { name: name.into() }
}
/// The engine's answer to the agent call `id` doing `action`.
fn agent(
    host: &mut SyntheticHost,
    run: &mut Run,
    id: &str,
    action: AgentAction,
) -> Result<Option<String>> {
    let call = AgentCall {
        tool_call_id: id.into(),
        action,
        store: None,
    };
    engine().await_children(host, run, &call)
}
/// A host that started the children `A` and `B`.
fn parent() -> SyntheticHost {
    let mut host = host(Vec::new());
    for name in ["A", "B"] {
        let child = Record::Child {
            name: name.into(),
            profile: "worker".into(),
            dispatch: None,
        };
        host.append(child).unwrap();
    }
    host
}
fn first_pending(host: &SyntheticHost) -> String {
    host.history()
        .inputs
        .pending()
        .next()
        .unwrap()
        .text
        .to_string()
}
#[test]
fn engine_child_stop_has_a_finite_reporting_deadline_and_keeps_unfinished_activity() {
    let mut host = host(Vec::new());
    host.child_activity.push_back(running(&["slow"]));
    let before = host.now();
    agent(&mut host, &mut Run::default(), "stop", stop("slow")).unwrap();
    assert_eq!(host.child_stops, ["slow"]);
    assert_eq!(host.child_waiting, [true, false]);
    assert_eq!(host.now().since(before), 2_000);
    assert!(
        host.child_probes == 3,
        "bounded fact collection, not a busy loop"
    );
    let names = ["slow".to_owned()];
    let activity = host.probe(&names, &[]).unwrap();
    assert!(activity.running.contains("slow"));
    assert!(host.now() >= Moment::from_millis(2_000));
}
#[test]
fn engine_wait_finishes_on_first_entry_child_completion_not_a_preexisting_idle_child() {
    let mut host = host(Vec::new());
    host.child_activity
        .extend([running(&["B", "C"]), running(&["C"])]);
    let before = host.now();
    let action = wait(&["idle", "B", "C"], None);
    agent(&mut host, &mut Run::default(), "wait", action).unwrap();
    assert_eq!(host.child_probes, 3);
    assert_eq!(host.now().since(before), 0);
    assert_eq!(host.child_boundaries, [None]);
    assert_eq!(host.child_unwatches.len(), 2);
    assert!(host.child_stops.is_empty());
    assert_eq!(host.child_waiting, [true, false]);
}
/// An assistant reply calling `agent` with `arguments` as `id`.
fn delegation(id: &str, arguments: &str) -> Message {
    let mut message = Message::text(Role::Assistant, String::new());
    let function = Function {
        name: "agent".into(),
        arguments: arguments.into(),
    };
    message.tool_calls.push(Call {
        function,
        ..Call::shell(id.into(), "{}".into())
    });
    message
}
/// The policy that allowed `id`, a shell `command` or a child of `agent`.
fn allowed(id: &str, command: Option<&str>, agent: Option<&str>) -> Record {
    Record::Policy(PolicyRecord {
        layer: 0,
        tool_call_id: id.into(),
        command: command.map(Into::into),
        mcp: None,
        agent: agent.map(Into::into),
        decision: Some(Action::Allow),
        rule: None,
        why: None,
        approval: None,
        loads: Vec::new(),
    })
}
/// The dispatch of `id` at the end of `host`'s log so far.
fn dispatched(host: &SyntheticHost, id: &str) -> Dispatch {
    let line = |r: &Record| serde_json::to_vec(r).unwrap().len() as u64 + 1;
    let parent_bytes = host.records.iter().map(line).sum();
    Dispatch {
        turn: 1,
        tool_call_id: id.into(),
        parent_bytes,
    }
}
fn delegated(dispatch: &Dispatch) -> ChildActivity {
    ChildActivity {
        delegated: [dispatch.clone()].into(),
        ..Default::default()
    }
}
fn append_message(host: &mut SyntheticHost, message: Message) {
    host.append(Record::Message {
        input: None,
        message,
    })
    .unwrap();
}
#[test]
fn missing_parent_child_association_reconciles_from_exact_child_admission_without_replay() {
    let mut host = host(Vec::new());
    let arguments = r#"{"name":"helper","profile":"worker","prompt":"same text"}"#;
    let mut message = delegation("delegation", arguments);
    let other = r#"{"command":"printf no-effect"}"#;
    message
        .tool_calls
        .push(Call::shell("other".into(), other.into()));
    append_message(&mut host, message);
    host.append(allowed("delegation", None, Some("worker")))
        .unwrap();
    host.append(allowed("other", Some("printf no-effect"), None))
        .unwrap();
    // Independent physical fence oracle: no Trace, turn, input body or child
    // name match can substitute for this exact original policy-batch end.
    let dispatch = dispatched(&host, "delegation");
    host.child_activity.push_back(delegated(&dispatch));
    engine().recover(&mut host).unwrap();
    assert_eq!(host.history().children["helper"].sent, 1);
    assert_eq!(host.history().dispatches.get("helper"), Some(&dispatch));
    assert!(host.effects.is_empty());
    assert!(host.sent.is_empty());
    let records = host.records.len();
    engine().recover(&mut host).unwrap();
    let reopened = host.records.len();
    assert_eq!(
        reopened, records,
        "reopen never resends or recounts an association"
    );
}
#[test]
fn authored_unanswered_rebound_calls_are_context_not_recovery_or_execution() {
    let mut host = host(Vec::new());
    let mut message = Message::text(Role::Assistant, String::new());
    let call = Call::shell("reused".into(), r#"{"command":"touch effect"}"#.into());
    message.tool_calls.push(call);
    let new = || Entry::New(Box::new(message.clone()));
    let messages = vec![Entry::Keep(host.history().sources[0]), new(), new()];
    host.append(Record::Edit {
        kind: lh_core::record::EditKind::Manual,
        tokens: None,
        messages,
        frame: None,
    })
    .unwrap();
    let records = host.records.len();
    engine().recover(&mut host).unwrap();
    assert_eq!(host.records.len(), records);
    assert!(host.history().transcript.pending().is_empty());
    assert_eq!(host.history().tool_index, 0);
    assert!(host.history().outputs.is_empty());
    let error = engine().call(&mut host, &mut Run::default()).err().unwrap();
    assert_eq!(error.name(), "UnrepresentableChatTranscript");
    assert!(host.sent.is_empty());
    assert!(host.effects.is_empty());
    assert_eq!(host.discoveries, 0);
    assert!(!tool_answered(&host));
}

#[test]
fn editing_a_possibly_issued_id_does_not_transfer_its_reserved_artifact_to_authored_context() {
    let mut host = host(Vec::new());
    let shell = |arguments: &str| {
        let mut message = Message::text(Role::Assistant, String::new());
        message
            .tool_calls
            .push(Call::shell("rebound".into(), arguments.into()));
        message
    };
    append_message(
        &mut host,
        shell(r#"{"command":"printf made","store":"old"}"#),
    );
    host.append(allowed("rebound", Some("printf made"), None))
        .unwrap();
    assert_eq!(host.history().call_artifact("rebound"), Some(0));
    host.files
        .insert("tool-0.bin".into(), "old bytes are not permission".into());
    let authored = shell(r#"{"command":"touch effect","store":"new"}"#);
    let messages = vec![
        Entry::Keep(host.history().sources[0]),
        Entry::Keep(host.history().sources[1]),
        Entry::New(Box::new(authored)),
    ];
    host.append(Record::Edit {
        kind: lh_core::record::EditKind::Manual,
        tokens: None,
        messages,
        frame: None,
    })
    .unwrap();
    let records = host.records.len();
    engine().recover(&mut host).unwrap();
    assert_eq!(host.records.len(), records);
    assert_eq!(host.history().call_artifact("rebound"), None);
    let index = host.history().tool_index;
    assert_eq!(index, 1, "actual reservation is not erased or spent again");
    assert!(host.history().outputs.is_empty());
    assert!(host.effects.is_empty());
}

#[test]
fn original_child_occurrence_reconciles_after_edit_without_repairing_a_rebound_authored_call() {
    let mut host = host(Vec::new());
    let original = r#"{"name":"original-child","profile":"worker","prompt":"old"}"#;
    append_message(&mut host, delegation("same-id", original));
    host.append(allowed("same-id", None, Some("worker")))
        .unwrap();
    let dispatch = dispatched(&host, "same-id");
    let authored = r#"{"name":"authored-child","profile":"different","prompt":"new"}"#;
    let authored = Entry::New(Box::new(delegation("same-id", authored)));
    let messages = vec![Entry::Keep(host.history().sources[0]), authored];
    host.append(Record::Edit {
        kind: lh_core::record::EditKind::Manual,
        tokens: None,
        messages,
        frame: None,
    })
    .unwrap();
    assert!(host.history().transcript.pending().is_empty());
    host.child_activity.push_back(delegated(&dispatch));
    engine().recover(&mut host).unwrap();
    let history = host.history();
    assert_eq!(history.children["original-child"].profile, "worker");
    assert_eq!(history.dispatches.get("original-child"), Some(&dispatch));
    assert!(!history.children.contains_key("authored-child"));
    assert_eq!(history.unresolved_children().count(), 0);
    assert!(host.effects.is_empty());
    assert!(host.sent.is_empty());
    assert!(!tool_answered(&host));
}

#[test]
fn child_watch_registration_precedes_every_chunk_of_both_entry_snapshots() {
    let mut host = host(Vec::new());
    let names: Vec<_> = (0..33).map(|n| format!("child-{n}")).collect();
    let all: Vec<&str> = names.iter().map(String::as_str).collect();
    host.child_activity
        .extend([running(&all), ChildActivity::default()]);
    agent(&mut host, &mut Run::default(), "chunks", wait(&all, None)).unwrap();
    assert_eq!(host.child_registrations, [names.clone(), names]);
    assert_eq!(
        host.child_probes, 9,
        "three chunks per snapshot, no clock polling"
    );
    let snapshots = &host.child_snapshots;
    for chunk in [&snapshots[..6], &snapshots[6..]] {
        assert!(
            chunk
                .iter()
                .all(|watch| *watch == chunk[0] && watch.is_some())
        );
    }
    assert_ne!(snapshots[0], snapshots[6]);
    assert_eq!(host.child_unwatches.len(), 2);
    assert_eq!(host.now().millis(), 0);
}
#[test]
fn child_wait_optional_timeout_is_one_absolute_deadline_not_periodic_polls() {
    let mut host = host(Vec::new());
    let external = ChildActivity {
        external: names(&["foreign"]),
        ..Default::default()
    };
    host.child_activity.push_back(external);
    let action = wait(&["foreign"], Some(7));
    agent(&mut host, &mut Run::default(), "deadline", action).unwrap();
    assert_eq!(host.now(), Moment::from_millis(7_000));
    assert_eq!(host.child_boundaries, [Some(Moment::from_millis(7_000))]);
    assert_eq!(host.child_probes, 3);
    assert!(
        host.child_stops.is_empty(),
        "timeout never cancels foreign work"
    );
}
#[test]
fn ordinary_input_interrupts_wait_but_not_the_child_stop_reporting_deadline() {
    for stopping in [false, true] {
        let mut host = host(Vec::new());
        host.child_activity.push_back(running(&["slow"]));
        host.child_inboxes
            .push_back(idle(accepted(1, "ordinary arrival"), Intent::Run));
        let mut run = Run::default();
        let action = if stopping {
            stop("slow")
        } else {
            wait(&["slow"], None)
        };
        agent(&mut host, &mut run, "arrival", action).unwrap();
        let (ms, boundaries, probes) = if stopping { (2_000, 2, 4) } else { (0, 1, 3) };
        assert_eq!(host.now(), Moment::from_millis(ms));
        assert_eq!(host.child_boundaries.len(), boundaries);
        assert_eq!(host.child_probes, probes);
        assert!(run.inputs.first().is_some());
        assert_eq!(first_pending(&host), "ordinary arrival");
        assert_eq!(host.child_stops.len(), usize::from(stopping));
    }
}
#[test]
fn approval_completion_waits_for_all_owned_children_not_only_the_first_event() {
    let mut host = parent();
    host.child_activity
        .extend([running(&["A", "B"]), running(&["B"]), running(&[])]);
    let text = "ordinary arrival during approval cleanup";
    host.child_inboxes
        .push_back(idle(accepted(1, text), Intent::Run));
    let mut run = Run::default();
    let approval = Ok(Outcome::ApprovalRequired);
    engine()
        .finish_children(&mut host, &mut run, &approval)
        .unwrap();
    let boundaries = &host.child_boundaries;
    let all = "input and the first completion do not end all-owned cleanup";
    assert_eq!(boundaries, &[None, None, None], "{all}");
    assert_eq!(host.child_stops, ["A", "B"]);
    assert_eq!(host.child_unwatches.len(), 4);
    assert!(run.inputs.first().is_some());
    assert_eq!(first_pending(&host), text);
    assert_eq!(host.now().millis(), 0);
}
#[test]
fn a_child_boundary_stop_releases_the_registration_without_changing_the_clock() {
    let mut host = host(Vec::new());
    host.child_activity.push_back(running(&["child"]));
    host.child_inboxes.push_back(Idle {
        intent: Intent::Stop,
        ..Default::default()
    });
    let action = wait(&["child"], None);
    let error = agent(&mut host, &mut Run::default(), "cancel", action).unwrap_err();
    assert_eq!(error.name(), Error::CANCELLED);
    assert_eq!(host.child_unwatches.len(), 1);
    assert_eq!(host.child_waiting, [true, false]);
    assert!(host.child_stops.is_empty());
    assert_eq!(host.now().millis(), 0);
}
#[test]
fn a_stop_during_approval_cleanup_ends_the_turn_cancelled() {
    let close = Idle {
        intent: Intent::Stop,
        close: true,
        ..Default::default()
    };
    for inbox in [
        Idle {
            intent: Intent::Stop,
            ..Default::default()
        },
        close,
        Idle {
            intent: Intent::Force,
            ..Default::default()
        },
    ] {
        let mut host = parent();
        host.child_activity.push_back(running(&["A", "B"]));
        host.child_inboxes.push_back(inbox);
        let mut run = Run::default();
        let result = engine().finish_children(&mut host, &mut run, &Ok(Outcome::ApprovalRequired));
        assert_eq!(result.unwrap_err().name(), Error::CANCELLED);
        assert!(!run.stopped);
        assert_eq!(host.child_stops, ["A", "B"]);
    }
}

#[test]
fn a_wait_error_during_approval_cleanup_keeps_its_cause() {
    let mut host = parent();
    host.child_activity.push_back(running(&["A", "B"]));
    host.fail_watch_at = Some(1);
    let mut run = Run::default();
    let result = engine().finish_children(&mut host, &mut run, &Ok(Outcome::ApprovalRequired));
    assert!(result.is_err(), "the wait failure cannot become absence");
    assert_eq!(host.child_stops, ["A", "B"]);
}

#[test]
fn a_stop_during_approval_cleanup_is_published_as_cancelled() {
    let mut host = shell_host(vec![calls(TWO)]);
    for name in ["A", "B"] {
        let child = Record::Child {
            name: name.into(),
            profile: "worker".into(),
            dispatch: None,
        };
        host.append(child).unwrap();
    }
    host.approvals.push_back(Approval::AllowOnce);
    host.child_activity.push_back(running(&["A", "B"]));
    host.child_inboxes.push_back(Idle {
        intent: Intent::Stop,
        ..Default::default()
    });
    let mut engine = Engine::open(asking(), lh_testkit::sha256, b"approval-stop");
    let error = serve(&mut engine, &mut host, "work", 1).unwrap_err();
    assert_eq!(error.name(), Error::CANCELLED);
    let done = (host.records.iter().rev()).find_map(|record| match record {
        Record::Done { outcome, error, .. } => Some((*outcome, error.as_deref())),
        _ => None,
    });
    assert_eq!(
        done,
        Some((None, Some(Error::CANCELLED))),
        "the durable end is a cancel with no outcome"
    );
}

#[test]
fn a_stopped_run_waits_through_its_stop_for_its_children_until_close_or_force() {
    let stopped = |children: &[&str], inbox: Option<Idle>| {
        let mut host = parent();
        let activity = [
            running(children),
            running(children),
            running(&["B"]),
            running(&[]),
        ];
        host.child_activity.extend(activity);
        host.child_inboxes.extend(inbox);
        host.stop();
        let cancelled = Err(Error::new(Error::CANCELLED));
        let result = engine().finish_children(&mut host, &mut Run::default(), &cancelled);
        (host, result)
    };
    // The first stop ended the run's own work; its children end on their own.
    let (host, result) = stopped(&["A", "B"], None);
    assert!(!result.unwrap());
    assert_eq!(host.child_stopped, [true, true, true]);
    assert_eq!(host.child_waiting, [true, false]);
    assert_eq!(
        host.child_stops,
        ["A", "B"],
        "only reporting handles remain"
    );
    assert_eq!(host.now().millis(), 0);
    // Teardown, a parent's stop or a send-now still end the wait at once.
    let close = Idle {
        intent: Intent::Stop,
        close: true,
        ..Default::default()
    };
    for inbox in [
        close,
        Idle {
            intent: Intent::Force,
            ..Default::default()
        },
    ] {
        let (host, result) = stopped(&["A", "B"], Some(inbox));
        assert_eq!(result.unwrap_err().name(), Error::CANCELLED);
        assert_eq!(host.child_stopped, [true]);
        assert_eq!(host.child_stops, ["A", "B"]);
    }
    // No running child: nothing to wait for, as before.
    let (host, result) = stopped(&[], None);
    assert!(!result.unwrap());
    assert!(host.child_boundaries.is_empty());
    assert!(host.child_stops.is_empty());
}

#[test]
fn compaction_is_one_summary_only_edit_with_a_verbatim_tail_on_every_wire() {
    for wire in [
        Wire::ChatCompletions,
        Wire::OpenaiResponses,
        Wire::AnthropicMessages,
    ] {
        let engine = engine();
        let mut host = host_with_wire(
            wire,
            vec![Reply::text("checkpoint"), Reply::text("continued")],
        );
        let source = host.history().sources[1];
        let before = host.records.len();
        engine
            .compact(&mut host, &mut Run::default(), Some("keep exact paths"))
            .unwrap();
        assert_eq!(host.history().messages.len(), 3);
        assert_eq!(
            host.history().messages[1].content.as_deref(),
            Some("checkpoint")
        );
        assert_eq!(host.history().sources[2], source);
        let records = &host.records[before..];
        assert_eq!(
            records
                .iter()
                .filter(|record| matches!(record, Record::Edit { .. }))
                .count(),
            1
        );
        assert!(
            !records
                .iter()
                .any(|record| matches!(record, Record::Message { .. }))
        );
        assert!(
            host.history()
                .messages
                .iter()
                .all(|m| m.role != Role::User || m.prompt.is_none())
        );
        let request = String::from_utf8_lossy(&host.sent[0].body);
        assert!(request.contains("Summarize.") && request.contains("keep exact paths"));
        engine.call(&mut host, &mut Run::default()).unwrap();
        let next = String::from_utf8_lossy(&host.sent[1].body);
        assert!(next.contains("Continue the user's task") && next.contains("checkpoint"));
        assert!(!next.contains("Summarize.") && !next.contains("keep exact paths"));
        assert_eq!(
            engine
                .compact(&mut host, &mut Run::default(), None)
                .unwrap_err()
                .name(),
            "NothingToCompact"
        );
    }
}

#[test]
fn failed_summary_leaves_both_context_and_display_unchanged() {
    for reply in [Reply::status(400), raw("data: {\"choices\":[{\"delta\":{\"content\":\"cut\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n".into())] {
        let mut host = host(vec![reply]);
        let before = host.history().messages.clone();
        let rows = host.history().display.len();
        assert!(engine().compact(&mut host, &mut Run::default(), None).is_err());
        assert_eq!(host.history().messages, before);
        assert!(host.history().display.len() >= rows); // Accounting remains durable.
        assert!(host.records.iter().all(|record| !matches!(record, Record::Edit { .. })));
        assert_eq!(host.sent.len(), 1);
    }
}

#[test]
fn context_trigger_includes_local_additions_and_is_invalidated_by_an_edit() {
    let mut host = host(Vec::new());
    let initial = host.history().context_tokens();
    let attempt = Attempt {
        attempt: 1,
        usage: Some(usage(100, 5)),
        body_sha256: "0123456789abcdef".into(),
        ..Attempt::default()
    };
    host.append(Record::Attempt(attempt.clone())).unwrap();
    assert_eq!(host.history().context_tokens(), 100);
    host.append(Record::Message {
        input: None,
        message: Message::text(Role::Assistant, "answer".repeat(100)),
    })
    .unwrap();
    assert!(host.history().context_tokens() > 200);
    let mut summary = attempt;
    summary.summary = true;
    summary.usage = Some(usage(1, 1));
    let tokens = host.history().context_tokens();
    host.append(Record::Attempt(summary)).unwrap();
    assert_eq!(host.history().context_tokens(), tokens);
    assert_eq!(host.history().usage.last.unwrap().prompt_tokens, 100);
    host.append(Record::Edit {
        kind: lh_core::record::EditKind::Manual,
        tokens: None,
        frame: None,
        messages: vec![
            Entry::Keep(host.history().sources[0]),
            Entry::Keep(host.history().sources[1]),
        ],
    })
    .unwrap();
    assert_eq!(host.history().context_tokens(), initial);
}

#[test]
fn automatic_summary_failure_pauses_instead_of_sending_the_old_context() {
    let (mut engine, mut host) = serving(
        json!({"compact_threshold":1}),
        vec![Reply::status(400), Reply::text("must not run")],
    );
    let error = serve(&mut engine, &mut host, "work", 1).unwrap_err();
    assert_eq!(error.name(), "HttpStatus");
    assert_eq!(host.sent.len(), 1);
    assert!(host.effects.is_empty());
}

#[test]
fn summary_overflow_has_one_reduced_attempt_and_never_changes_context_on_failure() {
    let overflow = || Reply {
        status: 400,
        raw: Some(r#"{"error":{"message":"context length exceeded"}}"#.into()),
        ..Reply::default()
    };
    let mut host = host(vec![overflow(), overflow(), Reply::text("never requested")]);
    for message in [
        Message::text(Role::Assistant, "old work ".repeat(10_000)),
        Message::text(Role::User, "latest work".into()),
    ] {
        host.append(Record::Message {
            input: None,
            message,
        })
        .unwrap();
    }
    let engine = engine();
    let before = host.history().messages.clone();
    assert_eq!(
        engine
            .compact(&mut host, &mut Run::default(), None)
            .unwrap_err()
            .name(),
        "ContextTooLarge"
    );
    assert_eq!(host.sent.len(), 2);
    assert!(host.sent[1].body.len() < host.sent[0].body.len());
    assert_eq!(host.history().messages, before);
    assert!(host.effects.is_empty());
}

#[test]
fn summary_tool_calls_never_execute_or_enter_the_log() {
    let response = lh_testkit::events(&[json!({"choices":[{"index":0,"delta":{"tool_calls":[
        lh_testkit::call(0, "bad", "touch must-not-run")
    ]},"finish_reason":"tool_calls"}]})])
        + "data: [DONE]\n\n";
    let mut host = host(vec![raw(response)]);
    assert_eq!(
        engine()
            .compact(&mut host, &mut Run::default(), None)
            .unwrap_err()
            .name(),
        "SummaryToolCall"
    );
    assert!(host.effects.is_empty());
    assert!(
        host.records
            .iter()
            .all(|record| !matches!(record, Record::Edit { .. } | Record::Policy(_)))
    );
}

#[test]
fn oversized_initial_input_pauses_before_delivery_or_a_provider_request() {
    let (mut engine, mut host) = serving(
        json!({"context_tokens":1024, "compact_reserve":512}),
        vec![],
    );
    let error = serve(&mut engine, &mut host, &"large input ".repeat(10_000), 1).unwrap_err();
    assert_eq!(error.name(), "ContextTooLarge");
    assert!(host.sent.is_empty() && host.delivered.is_empty() && host.effects.is_empty());
    assert_eq!(host.history().messages.len(), 1);
}

#[test]
fn summary_model_override_never_changes_the_session_frame() {
    let engine = Engine::open(
        settings(json!({"compaction":{"summary_model":"summary-only"}})),
        lh_testkit::sha256,
        b"session",
    );
    let mut host = host(vec![Reply::text("checkpoint"), Reply::text("continued")]);
    engine
        .compact(&mut host, &mut Run::default(), None)
        .unwrap();
    engine.call(&mut host, &mut Run::default()).unwrap();
    let bodies: Vec<Value> = host
        .sent
        .iter()
        .map(|sent| serde_json::from_slice(&sent.body).unwrap())
        .collect();
    assert_eq!(bodies[0]["model"], "summary-only");
    assert_eq!(bodies[1]["model"], "fixture");
    assert_eq!(host.history().frame.as_ref().unwrap().model, "fixture");
}
