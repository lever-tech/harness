use super::*;
use serde_json::json;

const SECRET: &str = "synthetic-secret-0123456789";

/// An exchange whose failure detail, place, and body hash are all secret.
fn attempt() -> Value {
    json!({"attempt":1,"http_status":200,"error":null,"detail":SECRET,"at":SECRET,
            "bytes":12,"ms":34,"retry_ms":500,"output_ms":[0,10],"answer_ms":[2,9],
            "usage":{"prompt_tokens":11,"completion_tokens":3},"timings":null,
            "body_sha256":"0123456789abcdef","unsent_thinking":3,"cost_usd_estimate":0.5})
}
/// A reply with everything the wire must drop: the provider's seal, the
/// prefix it was checked against, and the readable reasoning.
fn sealed() -> Value {
    json!({"type":"message","message":{"role":"assistant","content":"answer",
            "tool_calls":[{"id":"call-1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"ls\"}"}}],
            "reasoning":SECRET,"provider_state":{"output":[{"encrypted_content":SECRET,"type":"reasoning"}],
            "endpoint":"https://provider.invalid","wire":"openai_responses","model":"m","prefix":SECRET}}})
}
/// Every variant of `Record`, as the log holds them, so the table is
/// checked against the log and not against whatever a test happened to
/// build. The frame's instructions and tools, the settings' launcher, the
/// trace's origin, and a child's profile all carry the secret.
fn records() -> Vec<Record> {
    serde_json::from_value(json!([
            sealed(),
            {"type":"policy","tool_call_id":"call-1","command":"ls","agent":"kid","decision":"ask",
                "rule":7,"approval":"allow_once"},
            {"type":"edit","kind":"manual","messages":[{"role":"user","content":SECRET},{"start":1,"end":2,"slot":0}]},
            {"type":"frame","endpoint":"https://provider.invalid/v1","wire":"chat_completions",
                "model":"m","effort":null,"max_tokens":1024,"instructions":format!("you are {SECRET}"),
                "tools":[{"description":SECRET,"name":SECRET}],"extra_body":null,"cache_ttl":null},
            {"type":"settings","name":"own","profile":"work","effort":"low","shell":[SECRET]},
            {"type":"started","at_ms":7},
            merged(json!({"type":"attempt"}), attempt()),
            {"type":"trace","build":{"version":"0.0.0","revision":null,"dirty":null},"cost":null,
                "retry_budget_s":4,"idle_timeout_s":120,"command_timeout_s":120,"command_output_bytes":65536,
                "max_running_agents":4,"compact_threshold":null,
                "origin":{"turn":0,"tool_call_id":SECRET,"parent_bytes":1}},
            {"type":"child","name":"kid","profile":SECRET},
            {"type":"done","outcome":"completed","error":null,"detail":"boom","at":SECRET,"total_ms":99,"ended_unix_ms":1000,"by_phase":{"queued":99}},
            {"type":"warm","at_ms":1001,"phase":"idle","source":99,"exchange":attempt()},
        ]))
        .unwrap()
}
fn merged(mut value: Value, fields: Value) -> Value {
    (value.as_object_mut().unwrap()).extend(fields.as_object().unwrap().clone());
    value
}
fn crossed(record: &Record) -> Value {
    serde_json::to_value(Recorded::from_record(record).unwrap()).unwrap()
}

#[test]
fn every_record_has_a_wire_form_or_stays_in_the_authority() {
    let tag = |r: &Record| Recorded::from_record(r).map(|r| json!(r)["type"].clone());
    let tags: Vec<_> = records().iter().map(tag).collect();
    // The frame names the endpoint and tools; the trace the build and origin.
    let expected = json!([
        "message", "policy", "edit", null, "settings", "started", "attempt", null, "child", "done",
        "warm"
    ]);
    assert_eq!(json!(tags), expected);
}

#[test]
fn no_secret_crosses_in_a_record() {
    let mut wire = String::new();
    for record in records().iter().filter_map(Recorded::from_record) {
        wire.push_str(&serde_json::to_string(&record).unwrap());
    }
    let names = [
        SECRET,
        "provider_state",
        "body_sha256",
        "instructions",
        "diagnostic",
    ];
    for name in names.into_iter().chain(["\"at\":"]) {
        assert!(!wire.contains(name), "{name} reached the wire");
    }
}

#[test]
fn warming_redacts_exchange_secrets_and_round_trips_its_accounting() {
    let mut record = records().pop().unwrap();
    let Record::Warm(warm) = &mut record else {
        panic!("the last record warms")
    };
    warm.phase = crate::warming::Phase::Streaming;
    let value = crossed(&record);
    for secret in ["detail", "at", "body_sha256"] {
        assert!(value["exchange"].get(secret).is_none(), "{secret}");
    }
    let Recorded::Warm(warm) = serde_json::from_value(value).unwrap() else {
        panic!("expected warm record");
    };
    assert_eq!((warm.at_ms, warm.source), (1001, 99));
    let usage = Usage::parse(&json!({"prompt_tokens":11,"completion_tokens":3})).unwrap();
    assert_eq!(warm.exchange.usage, Some(usage));
    assert_eq!(warm.exchange.cost_usd_estimate, Some(0.5));
}

#[test]
fn a_message_carries_the_result_it_answers_and_never_the_seal() {
    let tool = json!({"type":"message","message":{"role":"tool","content":"out",
            "tool_call_id":"call-1","result":{"status":"exited","reason":"not_run","exit_code":0,
            "output_bytes":3,"elapsed_ms":1,"artifact":"artifact-0123456789abcdef"},
            "files":[{"type":"image/png","bytes":3,"width":1,"height":1,"sha256":"0011223344556677"}]}});
    let value = crossed(&serde_json::from_value(tool).unwrap());
    assert_eq!(value["type"], "message");
    let message = &value["message"];
    assert_eq!(
        (&message["role"], &message["tool_call_id"]),
        (&json!("tool"), &json!("call-1"))
    );
    assert_eq!(message["result"]["status"], "exited");
    assert_eq!(message["result"]["reason"], "not_run");
    assert_eq!(message["files"][0]["type"], "image/png");
    // A sealed reply keeps its text and its calls, and neither the seal
    // nor the reasoning it was built from.
    let value = crossed(&records()[0]);
    let message = &value["message"];
    assert_eq!(message["content"], "answer");
    assert_eq!(message["tool_calls"][0]["function"]["name"], "shell");
    assert!(message.get("provider_state").is_none());
    assert!(message.get("reasoning").is_none());
}

#[test]
fn the_bounded_fields_cross_and_the_host_ones_do_not() {
    let records = records();
    // A policy keeps the call, its command, the decision, and the answer;
    // the rule that decided and the child profile stay home. A settings
    // record keeps no launcher: it is a program, not a label. An edit is
    // the length it rewinds to, never the messages. A child is its name;
    // its profile is in the child's own log. A done keeps the one-line
    // detail and no place. An attempt carries its counts and no detail,
    // place, or body hash.
    let expected = json!([
        [1, {"type":"policy","tool_call_id":"call-1","command":"ls","decision":"ask",
            "approval":"allow_once"}],
        [4, {"type": "settings", "name": "own", "profile": "work", "effort": "low"}],
        [2, {"type": "edit", "kind": "manual"}],
        [5, {"type": "started", "at_ms": 7}],
        [8, {"type": "child", "name": "kid"}],
        [9, {"type":"done","outcome":"completed","error":null,"detail":"boom","total_ms":99,"ended_unix_ms":1000,"by_phase":{"queued":99}}],
        [6, {"type":"attempt","attempt":1,"http_status":200,"error":null,"bytes":12,"ms":34,
            "retry_ms":500,"output_ms":[0,10],"answer_ms":[2,9],
            "usage":{"prompt_tokens":11,"completion_tokens":3},"timings":null,
            "unsent_thinking":3,"cost_usd_estimate":0.5}],
    ]);
    for case in expected.as_array().unwrap() {
        let at = case[0].as_u64().unwrap() as usize;
        assert_eq!(crossed(&records[at]), case[1]);
    }
}

#[test]
fn the_recorded_tags_are_stable_and_every_record_round_trips() {
    let mcp = json!({"type":"policy","tool_call_id":"call-1",
            "mcp":{"server":"s","tool":"t"},"decision":null,"approval":null});
    let mut records = records();
    records.push(serde_json::from_value(mcp).unwrap());
    let mut tags = Vec::new();
    for recorded in records.iter().filter_map(Recorded::from_record) {
        let value = serde_json::to_value(&recorded).unwrap();
        tags.push(value["type"].clone());
        assert_eq!(serde_json::from_value::<Recorded>(value).unwrap(), recorded);
    }
    let expected = json!([
        "message", "policy", "edit", "settings", "started", "attempt", "child", "done", "warm",
        "policy"
    ]);
    assert_eq!(json!(tags), expected);
}
