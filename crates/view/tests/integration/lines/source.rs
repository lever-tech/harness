//! Source extraction keeps recorded text rather than terminal formatting.
use super::*;

/// Recorded messages, summaries and failures retain marks, blank lines and full details.
#[test]
fn recorded_sources_preserve_message_text_reasoning_summaries_and_errors() {
    let mirror = mirror(vec![
        started(1),
        user("one  \n\ntwo"),
        answer("**bold**\n\n`code`"),
        message(json!({"role": "assistant", "reasoning": "think\n\nagain"})),
        attempt(json!({"error": "Network", "detail": "first\nsecond"})),
        json!({"type": "edit", "kind": "compaction", "entries": [
            {"role": "assistant", "prompt": "checkpoint", "content": "**summary**\n\nmore"}
        ]}),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    for (seq, part, source) in [
        (1, Part::User, "one  \n\ntwo"),
        (2, Part::Text, "**bold**\n\n`code`"),
        (3, Part::Thought, "think\n\nagain"),
        (4, Part::Failure, "Network\nfirst\nsecond"),
        (5, Part::Edit, "**summary**\n\nmore"),
    ] {
        assert_eq!(lines.source(&node(seq, part)), source);
    }
}

/// Tool sources keep full labels and result text without policy reasons or execution facts.
#[test]
fn tool_sources_use_complete_labels_and_only_recorded_result_content() {
    for (name, args, expected) in [
        (
            "shell",
            json!({"command": "printf first\nprintf second"}),
            "printf first\nprintf second",
        ),
        (
            "agent",
            json!({"action": "send", "name": "review", "prompt": "first\nsecond"}),
            "review: first\nsecond",
        ),
        (
            "mcp",
            json!({"server": "docs", "tool": "find"}),
            "docs find",
        ),
        ("unknown", json!({}), "unknown"),
    ] {
        let mirror = mirror(vec![
            started(1),
            call(name, args),
            json!({"type": "policy", "tool_call_id": "a", "decision": "ask", "why": "not clipboard text"}),
            tool_result(json!({"status": "exited", "exit_code": 1, "elapsed_ms": 200})),
        ]);
        let env = Env::default();
        assert_eq!(
            Lines::new(&mirror, &env).source(&node(1, Part::Call(0))),
            format!("{expected}\nmodel saw this")
        );
    }
}

/// Stream and queue sources omit their presentation labels and preserve markdown.
#[test]
fn live_sources_keep_stream_and_queued_text_without_badges() {
    let mut mirror = mirror(vec![started(1), queued(8)]);
    mirror.apply(
        Event::Live(Live::Delta(Delta::Reasoning("consider\nthis".into()))),
        None,
        0,
        0,
    );
    mirror.apply(
        Event::Live(Live::Delta(Delta::Text("**answer**".into()))),
        None,
        0,
        0,
    );
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    assert_eq!(lines.source(&Key::Thinking), "consider\nthis");
    assert_eq!(lines.source(&Key::Saying), "**answer**");
    assert_eq!(lines.source(&Key::Queued(8)), "wait");
    assert_eq!(lines.source(&Key::Queued(9)), "");
}

/// Only footers fall back to rendering, and structural containers contribute no source.
#[test]
fn footers_use_two_hundred_columns_and_structural_nodes_have_no_source() {
    let mirror = mirror(vec![
        started(1),
        calls(&["a", "b"]),
        done(1),
        json!({"type": "rewind", "to": 0}),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let footer = Key::Footer(Id {
        seq: 0,
        part: Part::Turn,
    });
    let expected = words(
        lines
            .head(&footer, 200, true)
            .into_iter()
            .chain(lines.body(&footer, 200))
            .collect(),
    )
    .join("\n");

    assert_eq!(lines.source(&footer), expected);
    for key in [
        node(0, Part::Turn),
        node(1, Part::Work(0)),
        node(3, Part::Rewind),
    ] {
        assert_eq!(lines.source(&key), "");
    }
}
