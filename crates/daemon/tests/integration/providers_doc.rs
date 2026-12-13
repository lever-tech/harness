//! Drift test verifying that `crates/wire/src/providers.md` matches the live Rust constants
//! across `lh-core`, `lh-config`, `lh-wire`, `lh-host`, and `lh-session`, plus
//! bound-ordering invariants that prevent cross-crate timeout/retry mismatches.
use lh_config::settings::{
    API_KEY_TIMEOUT_S, EXTRA_BODY_LIMIT, IDLE_TIMEOUT_S, MODEL_ID_LIMIT, RETRY_BUDGET_S_DEFAULT,
    RETRY_BUDGET_S_LIMIT,
};
use lh_core::model::{Dialect, Wire};
use lh_session::{record::VERSION, retry};

const DOC: &str = include_str!("../../../wire/src/providers.md");

fn section(doc: &str, name: &str) -> String {
    let start = format!("<!-- BEGIN:{name} -->\n");
    let end = format!("\n<!-- END:{name} -->");
    let after = doc
        .split_once(&start)
        .unwrap_or_else(|| panic!("missing {start:?} in crates/wire/src/providers.md"))
        .1;
    after
        .split_once(&end)
        .unwrap_or_else(|| panic!("missing {end:?} in crates/wire/src/providers.md"))
        .0
        .to_owned()
}

fn render_wires() -> String {
    let mut out = String::from(
        "| Wire | Auth header | Efforts | Reserved body keys |\n| --- | --- | --- | --- |\n",
    );
    for wire in Wire::ALL {
        let auth = match wire {
            Wire::AnthropicMessages => "`x-api-key` + `anthropic-version: 2023-06-01`",
            Wire::GeminiInteractions => "`x-goog-api-key`",
            Wire::ChatCompletions | Wire::OpenaiResponses => "`authorization: Bearer <key>`",
        };
        let efforts = wire
            .efforts()
            .iter()
            .map(|e| format!("`{}`", e.label()))
            .collect::<Vec<_>>()
            .join(", ");
        let reserved = lh_wire::reserved_keys(wire)
            .iter()
            .map(|k| format!("`{k}`"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "| `{}` | {auth} | {efforts} | {reserved} |\n",
            wire.as_str()
        ));
    }
    out.trim_end().to_owned()
}

fn render_dialects() -> String {
    let mut out = String::from(
        "| Dialect | Valid wires | Auto-detected HTTPS host | Behavior |\n| --- | --- | --- | --- |\n",
    );
    for dialect in Dialect::ALL {
        let wires = Wire::ALL
            .into_iter()
            .filter(|wire| dialect.valid_for(*wire))
            .map(|wire| format!("`{}`", wire.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        let (host, behavior) = match dialect {
            Dialect::Standard => (
                "default / any",
                "Standard wire encoding; Chat replays `reasoning` text.",
            ),
            Dialect::Gemini => (
                "`generativelanguage.googleapis.com`",
                "Chat shim: sends `extra_body.google.thinking_config`, strips `<thought>` tags, replays `extra_content` thought signatures.",
            ),
            Dialect::OpenCode => (
                "`opencode.ai`",
                "Chat gateway: sends `x-opencode-session` header and replays `reasoning_content` (even empty).",
            ),
            Dialect::ChatGpt => (
                "`chatgpt.com`",
                "Responses backend: sends ChatGPT account header, `session-id`, and transient `x-codex-turn-state` affinity.",
            ),
        };
        out.push_str(&format!(
            "| `{}` | {wires} | {host} | {behavior} |\n",
            dialect.as_str()
        ));
    }
    out.trim_end().to_owned()
}

fn render_bounds() -> String {
    let rows = [
        ("Session log version", format!("`{VERSION}`")),
        (
            "Provider idle timeout (`IDLE_TIMEOUT_S`)",
            format!("`{IDLE_TIMEOUT_S} s`"),
        ),
        (
            "Default retry budget (`RETRY_BUDGET_S_DEFAULT`)",
            format!("`{RETRY_BUDGET_S_DEFAULT} s`"),
        ),
        (
            "Max retry budget (`RETRY_BUDGET_S_LIMIT`)",
            format!("`{RETRY_BUDGET_S_LIMIT} s`"),
        ),
        (
            "API key command timeout (`API_KEY_TIMEOUT_S`)",
            format!("`{API_KEY_TIMEOUT_S} s`"),
        ),
        (
            "Request body limit (`BODY_LIMIT`)",
            format!("`{} MiB`", lh_wire::BODY_LIMIT / (1024 * 1024)),
        ),
        (
            "Extra body limit (`EXTRA_BODY_LIMIT`)",
            format!("`{EXTRA_BODY_LIMIT} B`"),
        ),
        (
            "Model ID limit (`MODEL_ID_LIMIT`)",
            format!("`{MODEL_ID_LIMIT} B`"),
        ),
    ];
    let mut out = String::from("| Constant | Value |\n| --- | --- |\n");
    for (label, value) in rows {
        out.push_str(&format!("| {label} | {value} |\n"));
    }
    out.trim_end().to_owned()
}

fn render_retry() -> String {
    let join_str = |items: &[&str]| {
        items
            .iter()
            .map(|item| format!("`{item}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let statuses = retry::RETRYABLE_STATUS
        .iter()
        .map(|s| format!("`{s}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut out = String::from("| Class | Members |\n| --- | --- |\n");
    out.push_str(&format!(
        "| Network faults | {} |\n",
        join_str(&retry::NETWORK)
    ));
    out.push_str(&format!(
        "| Provider transient faults | {} |\n",
        join_str(&retry::PROVIDER)
    ));
    out.push_str(&format!(
        "| Retryable HTTP statuses | {statuses}, `{}` |\n",
        "500..=599"
    ));
    out.push_str(&format!(
        "| Server-error range (`SERVER`) | `{}..={}` |",
        retry::SERVER.start,
        retry::SERVER.end - 1
    ));
    out
}

#[test]
fn providers_doc_matches_rust_constants_and_bound_invariants_hold() {
    assert_eq!(section(DOC, "wires"), render_wires());
    assert_eq!(section(DOC, "dialects"), render_dialects());
    assert_eq!(section(DOC, "bounds"), render_bounds());
    assert_eq!(section(DOC, "retry"), render_retry());

    // Bound-ordering invariants: prevent cross-crate drift between transport,
    // credential command, and retry budget constants.
    const {
        assert!(API_KEY_TIMEOUT_S <= IDLE_TIMEOUT_S);
    }
    const {
        assert!(IDLE_TIMEOUT_S <= RETRY_BUDGET_S_LIMIT);
    }
    assert_eq!(
        u64::from(RETRY_BUDGET_S_DEFAULT) * 1000,
        retry::Budget::default().elapsed_ms
    );
}
