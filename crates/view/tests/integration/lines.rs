//! Text snapshots from handwritten records, independent of a live owner.
use super::common::*;
use lh_front::{Line, line::Style, width::columns};
use lh_session::{
    history::{Id, Part},
    machine::{Delta, Live},
    protocol::Event,
};
use lh_view::{
    outline::Content,
    page::{
        self, Key,
        lines::{Env, Lines},
    },
};
use serde_json::json;

/// Compare the actual terminal words while keeping style checks separate.
fn words(lines: Vec<Line>) -> Vec<String> {
    lines.into_iter().map(|line| line.text()).collect()
}

/// Read a node's header at the default snapshot width.
fn head(records: Vec<serde_json::Value>, key: Key) -> Vec<String> {
    let mirror = mirror(records);
    let env = Env::default();
    words(Lines::new(&mirror, &env).head(&key, 40))
}

/// Prompts keep their words, with no decoration, and answers use markdown spans.
#[test]
fn user_and_answer() {
    let mirror = mirror(vec![
        started(1),
        user("hello\n世界"),
        answer("**bold** and `code`\n\n- item"),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let prompt = lines.head(&node(1, Part::User), 40);

    assert_eq!(words(prompt.clone()), ["hello", "世界"]);
    assert!(
        prompt
            .iter()
            .flat_map(|line| &line.spans)
            .all(|(style, _)| *style == Style::Prompt)
    );
    // What a person wrote stands on the ground of their messages.
    assert!(prompt.iter().all(|line| line.paper == Some(Style::Paper)));

    let answer = lines.head(&node(2, Part::Text), 40);
    assert!(answer.iter().all(|line| line.paper.is_none()));
    assert_eq!(words(answer.clone()), ["bold and code", "", "- item"]);
    assert!(answer[0].spans.contains(&(Style::Strong, "bold".into())));
    assert!(answer[0].spans.contains(&(Style::Code, "code".into())));
}

/// What lh told the model stands where it was said, and is nobody's prompt.
#[test]
fn a_note_is_read_as_said_and_is_no_prompt() {
    let mirror = mirror(vec![
        started(1),
        note("[the session's shell changed]"),
        user("go"),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let key = node(1, Part::User);
    let said = lines.head(&key, 40);

    assert_eq!(words(said.clone()), ["[the session's shell changed]"]);
    assert!(
        said.iter()
            .flat_map(|line| &line.spans)
            .all(|(style, _)| *style == Style::Muted)
    );
    assert_eq!(lines.kind(&key), "note");
    assert_eq!(lines.kind(&node(2, Part::User)), "you");
}

/// Reasoning is secondary detail under a short stable head.
#[test]
fn thought() {
    let mirror = mirror(vec![
        started(1),
        message(json!({"role": "assistant", "reasoning": "consider\ncarefully"})),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let key = node(1, Part::Thought);

    assert_eq!(words(lines.head(&key, 40)), ["thought"]);
    let body = lines.body(&key, 40);
    assert_eq!(words(body.clone()), ["consider", "carefully"]);
    assert!(
        body.iter()
            .flat_map(|line| &line.spans)
            .all(|(style, _)| *style == Style::Muted)
    );
}

/// A shell uses its first command line, right-aligned facts and the model's output.
#[test]
fn shell() {
    let plain = mirror(vec![
        started(1),
        call("shell", json!({"command": "printf hello\npwd"})),
        tool_result(json!({"status": "exited", "exit_code": 0, "elapsed_ms": 200})),
    ]);
    let env = Env::default();
    let lines = Lines::new(&plain, &env);
    let key = node(1, Part::Call(0));

    assert_eq!(words(lines.head(&key, 24)), ["printf hello        0.2s"]);
    assert_eq!(words(lines.body(&key, 40)), ["model saw this"]);

    // A shell a profile named says where its command ran, and what it
    // loads when it runs none; what is copied is the command alone.
    for (arguments, said) in [
        (
            json!({"command": "select 1\nfrom t"}),
            "db select 1         0.2s",
        ),
        (json!({"load": "out"}), "db load             0.2s"),
    ] {
        let named = mirror(vec![
            started(1),
            call("db", arguments),
            tool_result(json!({"status": "exited", "exit_code": 0, "elapsed_ms": 200})),
        ]);
        let lines = Lines::new(&named, &env);
        let head = lines.head(&key, 24);

        assert_eq!(head[0].spans[0], (Style::Muted, "db ".to_owned()));
        assert_eq!(words(head), [said]);
        assert!(!lines.source(&key).starts_with("db"));
    }
}

/// All non-clean terminations remain visible, with their measured time when known.
#[test]
fn call_states() {
    let cases = [
        (json!({"status": "exited", "exit_code": 1}), "exit 1"),
        (json!({"status": "signaled", "signal": 9}), "signal 9"),
        (json!({"status": "timeout"}), "timeout"),
        (json!({"status": "cancelled"}), "cancelled"),
        (json!({"status": "skipped", "reason": "denied"}), "denied"),
        (json!({"status": "skipped", "reason": "not_run"}), "not run"),
        (
            json!({"status": "interrupted"}),
            "interrupted, may have run",
        ),
        (
            json!({"status": "exited", "exit_code": 0, "elapsed_ms": 62000}),
            "1m02s",
        ),
    ];

    for (facts, expected) in cases {
        let rows = head(
            vec![
                started(1),
                call("shell", json!({"command": "ls"})),
                tool_result(facts),
            ],
            node(1, Part::Call(0)),
        );
        assert_eq!(rows[0], format!("ls{:>38}", expected));
    }
}

/// Ask and deny keep the policy reason ahead of the model-visible tool message.
#[test]
fn policy() {
    for (decision, expected) in [("ask", "needs approval"), ("deny", "denied")] {
        let mirror = mirror(vec![
            started(1),
            call("shell", json!({"command": "ls"})),
            json!({"type": "policy", "tool_call_id": "a", "decision": decision, "why": "outside workspace"}),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        assert_eq!(words(lines.head(&key, 40)), [format!("ls{:>38}", expected)]);
        assert_eq!(words(lines.body(&key, 40)), ["outside workspace"]);
    }
}

/// Agent labels use the core's wording rather than a second action formatter.
#[test]
fn agent() {
    let rows = head(
        vec![
            started(1),
            call("agent", json!({"name": "review", "prompt": "check this"})),
        ],
        node(1, Part::Call(0)),
    );
    assert_eq!(rows, ["review: check this"]);
}

/// MCP labels contain the server and tool, with the same termination facts.
#[test]
fn mcp() {
    let rows = head(
        vec![
            started(1),
            call("mcp", json!({"server": "docs", "tool": "find"})),
            tool_result(json!({"status": "exited", "exit_code": 1, "elapsed_ms": 200})),
        ],
        node(1, Part::Call(0)),
    );
    assert_eq!(rows, ["docs find                  exit 1 · 0.2s"]);
}

/// A later reply proves a failure was retried; terminal failures are not guessed.
#[test]
fn failure() {
    let mirror = mirror(vec![
        started(1),
        attempt(json!({"error": "Overloaded", "http_status": 503, "detail": "try later"})),
        answer("recovered"),
        attempt(json!({"error": "Network", "http_status": 0})),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    assert_eq!(
        words(lines.head(&node(1, Part::Failure), 40)),
        ["Overloaded · 503 · retried"]
    );
    assert_eq!(
        words(lines.body(&node(1, Part::Failure), 40)),
        ["try later"]
    );
    assert_eq!(words(lines.head(&node(3, Part::Failure), 40)), ["Network"]);
}

/// Compaction measurements use only known sides; its checkpoint is markdown.
#[test]
fn edit() {
    let edit = json!({"type": "edit", "kind": "compaction", "entries": [{"role": "assistant", "prompt": "checkpoint", "content": "**summary**"}]});
    let measured = |count| {
        attempt(
            json!({"http_status": 200, "usage": {"prompt_tokens": count, "completion_tokens": 0}}),
        )
    };
    let mirror = mirror(vec![
        started(1),
        measured(247000),
        edit.clone(),
        measured(31000),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    assert_eq!(
        words(lines.head(&node(2, Part::Edit), 40)),
        ["compacted · 247k → 31k"]
    );
    assert_eq!(words(lines.body(&node(2, Part::Edit), 40)), ["summary"]);
    assert_eq!(
        head(vec![started(1), edit.clone()], node(1, Part::Edit)),
        ["compacted"]
    );
    assert_eq!(
        head(vec![started(1), edit, measured(31000)], node(1, Part::Edit)),
        ["compacted · 31k"]
    );
    assert_eq!(
        head(
            vec![
                started(1),
                json!({"type": "edit", "kind": "manual", "entries": []})
            ],
            node(1, Part::Edit)
        ),
        ["edited"]
    );
}

/// Closed work counts failed results and thoughts, and rewinds count abandoned turns.
#[test]
fn groups() {
    let mirror = mirror(vec![
        started(1),
        call("shell", json!({"command": "ls"})),
        tool_result(json!({"status": "exited", "exit_code": 0})),
        call("shell", json!({"command": "false"})),
        tool_result(json!({"status": "exited", "exit_code": 1})),
        answer("done"),
        message(json!({"role": "assistant", "reasoning": "hmm"})),
        done(1),
        started(2),
        user("next"),
        done(2),
        json!({"type": "rewind", "to": 7}),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    assert_eq!(
        words(lines.head(&node(1, Part::Work(1)), 40)),
        ["2 calls · 1 failed"]
    );
    assert_eq!(
        words(lines.head(&node(6, Part::Work(0)), 40)),
        ["1 thought"]
    );
    assert_eq!(
        words(lines.head(&node(11, Part::Rewind), 40)),
        ["rewound · 1 turn left behind"]
    );
}

/// Footer time and cost come from the turn, and its detail is a phase-ordered ledger.
#[test]
fn footer() {
    let mirror = mirror(vec![
        started(1),
        attempt(
            json!({"http_status": 200, "usage": {"prompt_tokens": 1200, "completion_tokens": 300, "cached_tokens": 400, "cost": 0.12}}),
        ),
        json!({"type": "done", "turn": 1, "outcome": "completed", "timing": {
            "total_ms": 130000, "ended_unix_ms": 48720000,
            "by_phase": {"tool": 30000, "thinking": 90000, "requested": 10000},
        }}),
    ]);
    let env = Env {
        utc_offset_seconds: 3600,
    };
    let lines = Lines::new(&mirror, &env);
    let key = Key::Footer(Id {
        seq: 0,
        part: Part::Turn,
    });

    assert_eq!(words(lines.head(&key, 40)), ["2m 10s · 14:32 · $0.12"]);
    assert_eq!(
        words(lines.body(&key, 40)),
        [
            "ended · 1970-01-01 14:32",
            "requested · 10s",
            "thinking · 1m 30s",
            "tool · 30s",
            "1.2k in · 300 out · 400 cached"
        ]
    );
}

/// Non-completed outcomes lead the footer; unpriced usage stays tokens, never a bound.
#[test]
fn footer_outcomes_and_unpriced_usage() {
    let key = Key::Footer(Id {
        seq: 0,
        part: Part::Turn,
    });
    for (outcome, prefix) in [
        ("cancelled", "cancelled"),
        ("approval_required", "approval required"),
        ("failed", "failed: Network"),
    ] {
        let mirror = mirror(vec![
            started(1),
            attempt(
                json!({"http_status": 200, "usage": {"prompt_tokens": 1200, "completion_tokens": 300}}),
            ),
            json!({"type": "done", "turn": 1, "outcome": outcome, "failure": {"error": "Network", "detail": "socket closed"},
                "timing": {"total_ms": 0, "ended_unix_ms": 0, "by_phase": {}}}),
        ]);
        let env = Env {
            utc_offset_seconds: -3600,
        };
        let lines = Lines::new(&mirror, &env);

        assert_eq!(
            words(lines.head(&key, 80)),
            [format!("{prefix} · 0s · 23:00 · 1.5k tok")]
        );
        assert_eq!(
            words(lines.body(&key, 80)),
            [
                "ended · 1969-12-31 23:00",
                "1.2k in · 300 out · 0 cached",
                "socket closed"
            ]
        );
    }
}

/// Live reasoning, markdown and queued prompts borrow the mirror's current values.
#[test]
fn live_and_queued() {
    let mut mirror = mirror(vec![started(1), queued(8)]);
    mirror.apply(Event::Live(Live::Delta(Delta::Reasoning(
        "consider".into(),
    ))));
    mirror.apply(Event::Live(Live::Delta(Delta::Text("**answer**".into()))));
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    assert_eq!(words(lines.head(&Key::Thinking, 40)), ["thinking"]);
    assert_eq!(words(lines.body(&Key::Thinking, 40)), ["consider"]);
    assert_eq!(words(lines.head(&Key::Saying, 40)), ["answer"]);
    assert_eq!(words(lines.head(&Key::Queued(8), 40)), ["queued · wait"]);
    assert_eq!(words(lines.head(&Key::Queued(9), 40)), Vec::<String>::new());
}

/// Wide characters and markdown structures fit at normal and narrow terminal widths.
#[test]
fn width_bound() {
    let mirror = mirror(vec![
        started(1),
        user("世界の長い言葉 and a long question"),
        answer(
            "# heading\n\n- **世界** and more words\n> quote here\n\n| name | value |\n|---|---|\n| 世界 | long long value |\n\n---\n```rust\nlet 世界 = 1;\n```",
        ),
        call(
            "shell",
            json!({"command": "世界 command long enough to clip\nignored"}),
        ),
        tool_result(json!({"status": "interrupted", "elapsed_ms": 62000})),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    for width in [40, 12, 1, 0] {
        for block in page::blocks(&mirror, page::Zoom::Steps) {
            for line in lines
                .head(&block.key, width)
                .into_iter()
                .chain(lines.body(&block.key, width))
            {
                assert!(columns(&line.text()) <= width, "{width}: {:?}", line.text());
            }
        }
    }
}

/// Known prices remain exact even when the tree lacks an unpriced-token subtotal.
#[test]
fn mixed_prices() {
    let mirror = mirror(vec![
        started(1),
        attempt(
            json!({"http_status": 200, "usage": {"prompt_tokens": 1000, "completion_tokens": 1, "cost": 0.12}}),
        ),
        attempt(
            json!({"http_status": 200, "usage": {"prompt_tokens": 2000, "completion_tokens": 2}}),
        ),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let key = Key::Footer(Id {
        seq: 0,
        part: Part::Turn,
    });

    assert_eq!(
        words(lines.head(&key, 80)),
        ["0s · 00:00 · $0.12 + unpriced tokens"]
    );
}

/// A resolved approval no longer claims to be waiting and preserves reason/output order.
#[test]
fn resolved_approval() {
    let mirror = mirror(vec![
        started(1),
        call(
            "shell",
            json!({"command": "abcdefghijklmnopqrstuvwxyz\npwd"}),
        ),
        json!({"type": "policy", "tool_call_id": "a", "decision": "ask", "why": "needs consent"}),
        tool_result(json!({"status": "exited", "exit_code": 0, "elapsed_ms": 200})),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let key = node(1, Part::Call(0));

    assert_eq!(words(lines.head(&key, 12)), ["abcdefg 0.2s"]);
    assert_eq!(
        words(lines.body(&key, 40)),
        ["needs consent", "model saw this"]
    );
}

/// A narrow header must not clip away the uncertainty in a tool's state.
#[test]
fn narrow_call_facts() {
    let mirror = mirror(vec![
        started(1),
        call("shell", json!({"command": "ls"})),
        tool_result(json!({"status": "interrupted"})),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let rows = words(lines.head(&node(1, Part::Call(0)), 12));

    assert_eq!(rows, ["ls", "interrupted,", "may have run"]);
}

/// The whole session screen uses the one outline's folds, gaps, gutters and cursor.
#[test]
fn session_screen() {
    use lh_view::{
        outline::{Outline, Step},
        paint::paint,
    };

    let mirror = mirror(vec![
        started(1),
        user("inspect"),
        call("shell", json!({"command": "ls"})),
        tool_result(json!({"status": "exited", "exit_code": 0})),
        call("shell", json!({"command": "pwd"})),
        tool_result(json!({"status": "exited", "exit_code": 0})),
        answer("**done**"),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let blocks = page::blocks(&mirror, page::Zoom::Steps);
    let mut outline = Outline::default();
    let footer = Key::Footer(Id {
        seq: 0,
        part: Part::Turn,
    });

    outline.toggle(footer);
    outline.lay(&blocks, &lines, 40, 12);
    outline.step(Step::Last);
    let screen = paint(&outline, 12);

    assert_eq!(
        words(screen.clone()),
        [
            "inspect",
            "",
            "├ ls",
            "└ pwd",
            "",
            "done",
            "",
            "▾ 0s · 00:00",
            "│ ended · 1970-01-01 00:00",
            "│ 0 in · 0 out · 0 cached",
            "",
            "",
        ]
    );
    assert_eq!(screen[5].spans.last().unwrap().0, Style::Strong);
    assert_eq!(screen[7].spans[0], (Style::Chrome, "▾ ".into()));
    assert!(screen[7..10].iter().all(|line| {
        line.spans
            .iter()
            .skip(1)
            .all(|(style, _)| *style == Style::Selection)
    }));

    outline.lay(&blocks, &lines, 40, 3);
    assert_eq!(
        words(paint(&outline, 3)),
        [
            "▾ 0s · 00:00",
            "│ ended · 1970-01-01 00:00",
            "│ 0 in · 0 out · 0 cached"
        ]
    );
}

/// Clipboard sources stay independent of display formatting.
mod source;
