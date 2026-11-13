#[test]
fn a_warm_body_changes_only_the_cap_and_leaves_the_request_as_it_was() {
    for wire in Wire::ALL {
        let cap = match wire {
            Wire::OpenaiResponses => "max_output_tokens",
            _ => "max_tokens",
        };
        for set in [Some(8192), None] {
            let mut body = json!({"model":"m","stream":true,"input":[1,2],
                    "metadata":{"user_id":"u"},"temperature":0.7});
            if let Some(set) = set {
                body[cap] = set.into();
            }
            let before = body.clone();
            let warm = warm_body(wire, &mut body).unwrap();
            assert_eq!(body, before, "{wire:?}");
            let mut expected = before.clone();
            expected[cap] = 1.into();
            assert_eq!(serde_json::from_slice::<Value>(&warm).unwrap(), expected);
        }
    }
}

#[test]
fn cap_aliases_budget_thinking_and_unstreamed_bodies_are_never_replayed() {
    let refused = |wire, body: &Value| warm_body(wire, &mut body.clone()).unwrap_err().name();
    for wire in Wire::ALL {
        let other = match wire {
            Wire::OpenaiResponses => "max_tokens",
            _ => "max_output_tokens",
        };
        for alias in ["max_completion_tokens", "max_new_tokens", other] {
            let body = json!({"stream": true, alias: 8192});
            assert_eq!(refused(wire, &body), "UnsafeWarmCap", "{wire:?} {alias}");
        }
        for body in [json!({"stream":false}), json!({}), json!([])] {
            assert_eq!(refused(wire, &body), "InvalidWarmRequest");
        }
        let large = json!({"stream":true,"input":"x".repeat(WARM_LIMIT)});
        assert_eq!(refused(wire, &large), "WarmRequestLimit");
    }
    let thinking = json!([{"type":"enabled","budget_tokens":1024},
            {"type":"adaptive","budget_tokens":1024}, {"type":"unknown"}, null]);
    for thinking in thinking.as_array().unwrap() {
        let body = json!({"stream":true,"thinking":thinking});
        assert_eq!(
            refused(Wire::AnthropicMessages, &body),
            "UnsafeWarmThinking"
        );
    }
    let mut adaptive = json!({"stream":true,"thinking":{"type":"adaptive"}});
    assert!(warm_body(Wire::AnthropicMessages, &mut adaptive).is_ok());
}

use super::*;
use serde_json::json;

#[test]
fn an_effort_names_itself_leads_with_the_default_and_parses_its_own_labels() {
    assert_eq!(Effort::ALL.len(), 8);
    assert_eq!(Effort::ANTHROPIC.len(), 6);
    assert!(!Effort::ANTHROPIC.contains(&Effort::Disabled));
    for effort in Effort::ALL {
        assert_eq!(Effort::parse(effort.label()), Some(effort));
    }
    assert_eq!(Effort::parse("xhigh"), Some(Effort::XHigh));
    assert_eq!(Effort::parse("XHigh"), None);
    assert_eq!(Effort::parse(""), None);
    assert_eq!(Effort::Default.wire(), None);
    assert_eq!(Effort::Disabled.wire(), Some("none"));
    assert_eq!(Effort::Max.wire(), Some("max"));
    assert_eq!(Wire::AnthropicMessages.efforts(), &Effort::ANTHROPIC);
    assert_eq!(Wire::ChatCompletions.efforts(), &Effort::ALL);
}

#[test]
fn the_written_names_are_the_ones_providers_and_profiles_use() {
    let written = [
        json!([
            Effort::Disabled,
            Effort::Default,
            Effort::XHigh,
            Effort::Minimal
        ]),
        json!([CacheTtl::FiveMinutes, CacheTtl::OneHour]),
        json!([
            Wire::ChatCompletions,
            Wire::OpenaiResponses,
            Wire::AnthropicMessages
        ]),
    ];
    let names = json!([
        ["none", "default", "xhigh", "minimal"],
        ["5m", "1h"],
        ["chat_completions", "openai_responses", "anthropic_messages"],
    ]);
    assert_eq!(json!(written), names);
    assert_eq!(
        serde_json::from_value::<Effort>(json!("xhigh")).unwrap(),
        Effort::XHigh
    );
    let ttl = serde_json::from_value::<CacheTtl>(json!("5m")).unwrap();
    assert_eq!(ttl, CacheTtl::FiveMinutes);
    assert_eq!(CacheTtl::default(), CacheTtl::OneHour);
    assert_eq!(Wire::default(), Wire::ChatCompletions);
}

#[test]
fn a_replys_reasoning_goes_in_the_field_its_backend_reads() {
    assert_eq!(Reasoning::default(), Reasoning::Text);
    assert_eq!(Reasoning::Text.field(), "reasoning");
    assert_eq!(Reasoning::Content.field(), "reasoning_content");
}

#[test]
fn an_edit_keeps_the_reasoning_items_that_still_say_what_they_did() {
    let edited = |wire: Wire, output: Value, prefix: Option<&str>| {
        let mut replay = Replay::new(wire, serde_json::from_value(output).unwrap());
        (replay.endpoint, replay.model) = ("https://a".into(), "m".into());
        replay.prefix = prefix.map(Into::into);
        wire.edited(&replay)
    };
    assert_eq!(edited(Wire::ChatCompletions, json!([]), None), None);
    // Responses keeps its reasoning items, and nothing else.
    let items = json!([
        {"type":"reasoning","id":"r","summary":[{"type":"summary_text","text":"t"}],"encrypted_content":"opaque-synthetic"},
        {"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"answer"}]},
    ]);
    let kept = edited(Wire::OpenaiResponses, items, Some("p")).unwrap();
    assert_eq!(kept.output.len(), 1);
    assert_eq!(kept.output[0]["type"], "reasoning");
    assert_eq!(
        (kept.endpoint.as_str(), kept.model.as_str()),
        ("https://a", "m")
    );
    // Responses keeps no prefix: the seal is checked against the text.
    assert_eq!(kept.prefix, None);
    // Nothing is kept when the items are not reasoning: no seal at all.
    let text = json!([{"type":"message","id":"m"}]);
    assert_eq!(edited(Wire::OpenaiResponses, text, None), None);
    // Claude keeps the thinking blocks that lead its output, and with
    // them the prefix they went after.
    let blocks = json!([
        {"type":"thinking","thinking":"thought-synthetic","signature":"sig-synthetic"},
        {"type":"redacted_thinking","data":"redacted-synthetic"},
        {"type":"text","text":"answer"},
    ]);
    let kept = edited(Wire::AnthropicMessages, blocks, Some("p")).unwrap();
    assert_eq!(kept.output.len(), 2);
    assert_eq!(kept.prefix.as_deref(), Some("p"));
    // Thinking after the answer is not the reply's seal.
    let late = json!([
        {"type":"text","text":"answer"},
        {"type":"thinking","thinking":"thought-synthetic","signature":"sig-synthetic"},
    ]);
    assert_eq!(edited(Wire::AnthropicMessages, late, None), None);
}
