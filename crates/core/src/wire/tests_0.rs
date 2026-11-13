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
