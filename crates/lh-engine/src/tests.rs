use crate::{
    Engine, Run,
    host::Renewal,
    model::{self, cache_key, provider_line, reasoning, retryable},
    settings::EngineSettings,
    synthetic::{self, Reply, SyntheticHost},
};
use lh_config::{document::Document, prompts::Prompts, settings::Config};
use lh_core::{
    conversation::{Message, Role},
    error::Error,
    record::{Frame, Record},
    usage::Usage,
    wire::Reasoning,
};
use serde_json::{Value, json};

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
        resume: "Go on.".into(),
        ..Prompts::default()
    };
    EngineSettings::of(&Config::parse(&path, &[document], None, |_| Ok(prompts)).unwrap())
}
fn engine() -> Engine {
    Engine::open(settings(json!({})), lh_testkit::sha256, b"session")
}
fn host(replies: Vec<Reply>) -> SyntheticHost {
    let frame = Frame {
        endpoint: "http://127.0.0.1:1/v1".into(),
        wire: lh_core::wire::Wire::ChatCompletions,
        model: "fixture".into(),
        effort: None,
        max_tokens: None,
        instructions: "instructions".into(),
        tools: Vec::new(),
        extra_body: None,
        cache_ttl: None,
    };
    let mut host = SyntheticHost::new(frame, replies);
    let message = Message::text(Role::User, "work".into());
    for record in [Record::Started { at_ms: 0 }, Record::Message { message }] {
        crate::host::Host::append(&mut host, record).unwrap();
    }
    host
}
fn attempts(host: &SyntheticHost) -> Vec<&lh_core::record::Attempt> {
    (host.records.iter())
        .filter_map(|r| match r {
            Record::Attempt(a) => Some(a),
            _ => None,
        })
        .collect()
}

/// Every table the engine runs alone plays to the records the binary runner
/// checks through the native host; the rest wait for tools (M20) and input
/// (M21) to move into the engine.
#[test]
fn synthetic_and_native_hosts_give_the_records_of_every_model_row() {
    let tables = [
        (
            "ask-auto-allow",
            include_str!("../../../tests/scenarios/ask-auto-allow.json"),
        ),
        (
            "ask-deny",
            include_str!("../../../tests/scenarios/ask-deny.json"),
        ),
        (
            "cancel-mid-stream",
            include_str!("../../../tests/scenarios/cancel-mid-stream.json"),
        ),
        (
            "child-spawn-and-wait",
            include_str!("../../../tests/scenarios/child-spawn-and-wait.json"),
        ),
        (
            "credential-renewal",
            include_str!("../../../tests/scenarios/credential-renewal.json"),
        ),
        (
            "error-after-decode-keeps-usage",
            include_str!("../../../tests/scenarios/error-after-decode-keeps-usage.json"),
        ),
        (
            "mcp-call",
            include_str!("../../../tests/scenarios/mcp-call.json"),
        ),
        (
            "prompt-done",
            include_str!("../../../tests/scenarios/prompt-done.json"),
        ),
        (
            "queued-input",
            include_str!("../../../tests/scenarios/queued-input.json"),
        ),
        (
            "retry-then-success",
            include_str!("../../../tests/scenarios/retry-then-success.json"),
        ),
    ];
    let mut played = Vec::new();
    for (name, source) in tables {
        let table: Value = serde_json::from_str(source).unwrap();
        let wire = table["wire"].as_str().unwrap_or("chat_completions");
        let mut fields = json!({"wire": wire});
        if wire == "anthropic_messages" {
            fields["max_tokens"] = 1024.into();
        }
        let Some(run) = synthetic::play(&table, settings(fields), lh_testkit::sha256) else {
            continue;
        };
        let names: Vec<&str> = (table["records"].as_array().unwrap().iter())
            .map(|r| r.as_str().unwrap())
            .collect();
        let start = names.iter().position(|r| *r == "started").unwrap() + 1;
        assert_eq!(run.records, names[start..], "{name}");
        if let Some(keys) = table["keys"].as_array() {
            let keys: Vec<usize> = keys.iter().map(|k| k.as_u64().unwrap() as usize).collect();
            assert_eq!(run.keys, keys, "{name}");
        }
        assert_eq!(
            run.keys.len() as u64,
            table["requests"].as_u64().unwrap(),
            "{name}"
        );
        played.push(name);
    }
    assert_eq!(
        played,
        [
            "cancel-mid-stream",
            "credential-renewal",
            "prompt-done",
            "retry-then-success"
        ]
    );
}

#[test]
fn a_late_success_after_a_cancel_keeps_its_usage() {
    let usage = Usage::parse(&json!({"prompt_tokens": 7, "completion_tokens": 2})).unwrap();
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
    let mut next = Run::default();
    engine.call(&mut host, &mut next).unwrap();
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
    let mut run = Run::default();
    engine.call(&mut host, &mut run).unwrap();
    let sent: Vec<_> = (host.sent.iter())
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
fn a_retry_waits_its_backoff_on_the_hosts_clock() {
    let mut host = host(vec![Reply::status(503), Reply::text("ok")]);
    engine().call(&mut host, &mut Run::default()).unwrap();
    let attempts = attempts(&host);
    assert_eq!(attempts[0].retry_ms, Some(500));
    assert!(crate::host::Host::now(&host).millis() >= 500);
}

#[test]
fn a_provider_message_is_one_bounded_safe_line() {
    assert_eq!(
        provider_line("Upstream failed:\n  this model\ttrains on data. ").as_deref(),
        Some("Upstream failed: this model trains on data.")
    );
    assert_eq!(provider_line(" \n\t "), None);
    let long = "x".repeat(400);
    let line = provider_line(&long).unwrap();
    assert_eq!(line, format!("{} …", "x".repeat(200)));
    let escaped = provider_line("a\u{1b}[31mred\u{7}").unwrap();
    assert_eq!(escaped, "a [31mred");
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
        let host = model::backend_host(endpoint);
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
        ("DuplicateToolCall", true),
        ("UnsupportedResponse", false),
        ("Cancelled", false),
    ] {
        assert_eq!(retryable(&Error::new(name), 0), expected, "{name}");
    }
}
