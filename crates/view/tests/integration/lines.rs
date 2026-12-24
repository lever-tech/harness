//! Text snapshots from handwritten records, independent of a live owner.
use super::common::*;
use lh_client::{
    history::{Id, Part},
    protocol::{Delta, Event, Live, Question},
};
use lh_front::{
    Line,
    line::{Span, Style},
    width::columns,
};
use lh_view::{
    outline::{Content, Outline, Part as Place},
    page::{
        self, Key, Zoom,
        lines::{Env, Held, Lines},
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
    words(Lines::new(&mirror, &env).head(&key, 40, true))
}

/// The file every withholding in these tests holds.
fn picture() -> serde_json::Value {
    json!({
        "type": "image/png", "bytes": 1024, "width": 480, "height": 300,
        "sha256": "a".repeat(64), "name": "render.png",
    })
}

/// A file a provider refused says so in one row, and what it said below it:
/// the retry that left it out is out, and nothing answers it yet.
#[test]
fn withheld() {
    let mirror = mirror(vec![
        started(1),
        json!({
            "type": "withheld",
            "files": [picture()],
            "detail": "ProviderRejected · status 400 · invalid PNG image",
        }),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let id = node(1, Part::Withheld);
    let row = "withheld · render.png, image/png 480x300, 1 KiB";
    let why = "the request that carried it was refused (400): \
               ProviderRejected · status 400 · invalid PNG image";

    assert_eq!(lines.kind(&id), "withheld");
    assert_eq!(lines.statement(&id), row);
    assert_eq!(lines.detail(&id), why);
    assert_eq!(words(lines.head(&id, 40, true)).join(" "), row);
    assert_eq!(lines.source(&id), format!("{row}\n{why}"));
}

/// The retry without the file was taken: that is what says the file was why
/// the request before it was refused.
#[test]
fn withheld_and_the_retry_taken() {
    let mirror = mirror(vec![
        started(1),
        json!({
            "type": "withheld",
            "files": [picture()],
            "detail": "ProviderRejected · status 400 · invalid PNG image",
        }),
        attempt(json!({"http_status": 200})),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let id = node(1, Part::Withheld);

    assert_eq!(
        lines.statement(&id),
        "withheld · render.png, image/png 480x300, 1 KiB"
    );
    assert_eq!(
        lines.detail(&id),
        "the request that carried it was refused (400), and the retry without it was \
         accepted: ProviderRejected · status 400 · invalid PNG image"
    );
}

/// The retry was refused as well, so the file was not the reason: it went
/// again, and the row says so without claiming the provider refused it.
#[test]
fn sent_again() {
    let mirror = mirror(vec![
        started(1),
        json!({
            "type": "withheld",
            "files": [picture()],
            "detail": "ProviderRejected · status 400 · invalid PNG image",
        }),
        attempt(json!({"http_status": 400, "error": "ProviderRejected"})),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let id = node(1, Part::Withheld);

    assert_eq!(
        lines.statement(&id),
        "sent again · render.png, image/png 480x300, 1 KiB"
    );
    assert_eq!(
        lines.detail(&id),
        "the request that carried it was refused (400), and the retry without it was \
         refused too: ProviderRejected · status 400 · invalid PNG image"
    );
}

/// Prompts keep their words, with no decoration, and answers use markdown spans.
/// The turn ended before the retry was answered, so nothing says the
/// provider would have refused it: the file goes again, and no attempt is
/// blamed for it.
#[test]
fn sent_again_when_the_turn_ended_first() {
    let mirror = mirror(vec![
        started(1),
        json!({
            "type": "withheld",
            "files": [picture()],
            "detail": "ProviderRejected · status 400 · invalid PNG image",
        }),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let id = node(1, Part::Withheld);

    assert_eq!(
        lines.statement(&id),
        "sent again · render.png, image/png 480x300, 1 KiB"
    );
    assert_eq!(
        lines.detail(&id),
        "the request that carried it was refused (400), and the retry without it was \
         never answered: ProviderRejected · status 400 · invalid PNG image"
    );
}

#[test]
fn user_and_answer() {
    let mirror = mirror(vec![
        started(1),
        user("hello\n世界"),
        answer("**bold** and `code`\n\n- item"),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let prompt = lines.head(&node(1, Part::User), 40, true);

    assert_eq!(words(prompt.clone()), ["hello", "世界"]);
    assert!(
        prompt
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style == Style::Prompt)
    );
    // What a person wrote stands on the ground of their messages.
    assert!(prompt.iter().all(|line| line.paper == Some(Style::Paper)));

    let answer = lines.head(&node(2, Part::Text), 40, true);
    assert!(answer.iter().all(|line| line.paper.is_none()));
    assert_eq!(words(answer.clone()), ["bold and code", "", "- item"]);
    assert!(
        answer[0]
            .spans
            .iter()
            .any(|span| (span.style, span.text.as_str()) == (Style::Strong, "bold"))
    );
    assert!(
        answer[0]
            .spans
            .iter()
            .any(|span| (span.style, span.text.as_str()) == (Style::Code, "code"))
    );
}

/// A message is shown as its words: the whitespace a model or a person left
/// at the head or the tail of one takes no row, and what a copy of it reads
/// is what stands on the screen. A reply, a thought and a prompt alike, and
/// the summary a compaction wrote.
#[test]
fn a_message_shows_its_words_with_no_whitespace_at_either_end() {
    let mirror = mirror(vec![
        started(1),
        user("\n\n  hello\n\n\t"),
        answer("\n\n  hello  \n\n"),
        message(json!({"role": "assistant", "reasoning": "\n  hello  \n\n"})),
        json!({"type": "edit", "kind": "compaction", "entries": [
            {"role": "assistant", "prompt": "checkpoint", "content": "\n\n  hello  \n\n"}
        ]}),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    // A prompt and a reply are one row of their own words, above and below
    // nothing, and a copy of either is that row.
    for key in [node(1, Part::User), node(2, Part::Text)] {
        assert_eq!(words(lines.head(&key, 40, true)), ["hello"]);
        assert_eq!(lines.source(&key), "hello");
        assert_eq!(lines.detail(&key), "hello");
    }

    // A thought shows one row whether closed or open, of its own words.
    let thought = node(3, Part::Thought);
    assert_eq!(words(lines.head(&thought, 40, true)), ["thought · hello"]);
    assert_eq!(words(lines.body(&thought, 40)), ["hello"]);
    assert_eq!(lines.source(&thought), "hello");
    assert_eq!(lines.detail(&thought), "hello");

    // A summary is a message written by no person: the same rule holds it.
    let summary = node(4, Part::Edit);
    assert_eq!(words(lines.body(&summary, 40)), ["hello"]);
    assert_eq!(lines.source(&summary), "hello");
    assert_eq!(lines.detail(&summary), "hello");
}

/// What a tool said back is a message the model read: the blank lines and the
/// spaces around it go, while its first line keeps the indentation it was
/// written with — a body drawn as written reads none of it away — and the
/// command that ran keeps the bytes it was given.
#[test]
fn a_tool_s_answer_keeps_the_indentation_of_its_first_line() {
    let env = Env::default();

    // Both a width markdown would call prose and one it would call a code
    // block: this body is drawn as written, so neither width is special.
    for indented in ["  hi", "    hi"] {
        let content = format!("\n\n{indented}  \n\n");
        let mirror = mirror(vec![
            started(1),
            call("shell", json!({"command": "echo hi"})),
            message(json!({
                "role": "tool", "tool_call_id": "a", "content": content,
                "result": {"status": "exited", "exit_code": 0},
            })),
        ]);
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        assert_eq!(words(lines.head(&key, 40, true)), ["echo hi"]);
        assert_eq!(words(lines.body(&key, 40)), [indented], "{indented:?}");
        assert_eq!(lines.source(&key), format!("echo hi\n{indented}"));
        assert_eq!(lines.detail(&key), indented);
    }
}

/// A reply that opens with four columns opens the code block markdown says
/// they are: the rows of it are drawn as written, in the code's own voice, and
/// a copy of the reply keeps the indentation. Three columns before a paragraph
/// are prose, and go with the whitespace at the edge.
#[test]
fn a_reply_that_opens_indented_opens_the_block_markdown_says_it_is() {
    let mirror = mirror(vec![
        started(1),
        answer("\n\n    let x = 1;\n    let y = 2;\n\nafter"),
        answer("\n\n  hello  \n\n"),
        answer("\n\n\tindented by a tab\n\n"),
        answer("\n\n  \tindented by a tab past two columns\n\n"),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let code = lines.head(&node(1, Part::Text), 40, true);

    assert_eq!(
        words(code.clone()),
        ["    let x = 1;", "    let y = 2;", "", "after"]
    );
    assert!(
        code[..2]
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style == Style::Muted),
        "four columns open a code row, and the row indented as it was is one too: {code:?}"
    );
    assert_eq!(
        lines.source(&node(1, Part::Text)),
        "    let x = 1;\n    let y = 2;\n\nafter",
        "a copy is drawn as it was written"
    );

    // Prose opens at the left edge however it was written.
    assert_eq!(words(lines.head(&node(2, Part::Text), 40, true)), ["hello"]);
    assert_eq!(lines.source(&node(2, Part::Text)), "hello");

    // Indentation is a column fact: a tab advances to the next tab stop, so it
    // opens a code block where four spaces do, at the left edge and after two
    // columns alike. A row is drawn with a tab stood in for four spaces
    // wherever it is, so the second of these stands six columns in.
    for (key, row) in [
        (node(3, Part::Text), "    indented by a tab"),
        (
            node(4, Part::Text),
            "      indented by a tab past two columns",
        ),
    ] {
        let tabbed = lines.head(&key, 40, true);

        assert_eq!(words(tabbed.clone()), [row], "{key:?}");
        assert!(
            tabbed[0]
                .spans
                .iter()
                .all(|span| span.style == Style::Muted),
            "a tab four columns in opens a code row: {tabbed:?}"
        );
    }
    assert_eq!(lines.source(&node(3, Part::Text)), "\tindented by a tab");
    assert_eq!(
        lines.source(&node(4, Part::Text)),
        "  \tindented by a tab past two columns"
    );
}

/// A message of nothing but whitespace shows as an empty one does: no row.
#[test]
fn a_message_of_only_whitespace_shows_no_row() {
    let mirror = mirror(vec![started(1), user(" \n\t\n "), answer("   ")]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    let blocks = page::blocks(&mirror, page::Zoom::Story);

    for key in [node(1, Part::User), node(2, Part::Text)] {
        // The block stands where its record put it, with nothing to show.
        assert!(blocks.iter().any(|block| block.key == key), "{key:?}");
        assert_eq!(words(lines.head(&key, 40, true)), Vec::<String>::new());
        assert_eq!(lines.source(&key), "");
        assert_eq!(lines.detail(&key), "");
    }
}

/// What lies between the edges of a message is the message's own: a blank
/// line between two paragraphs, and the indentation inside a fence.
#[test]
fn what_lies_between_a_message_s_edges_is_kept() {
    let mirror = mirror(vec![
        started(1),
        user("\n  one\n\n  two\n"),
        answer("\n\nfirst\n\n```\n  indented\n    more\n```\n\nlast\n\n"),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    // The two spaces before `one` went with the blank line above them: they
    // were the message's leading whitespace, not its second row's.
    assert_eq!(
        words(lines.head(&node(1, Part::User), 40, true)),
        ["one", "", "  two"]
    );
    assert_eq!(
        words(lines.head(&node(2, Part::Text), 40, true)),
        [
            "first",
            "",
            "```",
            "  indented",
            "    more",
            "```",
            "",
            "last"
        ]
    );
    assert_eq!(
        lines.source(&node(2, Part::Text)),
        "first\n\n```\n  indented\n    more\n```\n\nlast"
    );
}

/// What lh tells the model of what the session works with is the model's:
/// at every zoom no block stands for it, and the prompt after it is the
/// person's.
#[test]
fn a_note_is_not_shown() {
    let mirror = mirror(vec![
        started(1),
        note("[`shell`: commands run as the last argument of `sh -c`]"),
        user("go"),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    for zoom in [page::Zoom::Story, page::Zoom::Steps, page::Zoom::All] {
        let keys: Vec<Key> = (page::blocks(&mirror, zoom).into_iter())
            .map(|block| block.key)
            .collect();

        assert!(!keys.contains(&node(1, Part::User)), "{zoom:?}");
        assert!(keys.contains(&node(2, Part::User)), "{zoom:?}");
    }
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

    assert_eq!(words(lines.head(&key, 40, true)), ["thought · consider"]);
    let body = lines.body(&key, 40);
    assert_eq!(words(body.clone()), ["consider", "carefully"]);
    assert!(
        body.iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style == Style::Muted)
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

    assert_eq!(
        words(lines.head(&key, 24, true)),
        ["printf hello        0.2s"]
    );
    assert_eq!(
        words(lines.body(&key, 40)),
        ["request · printf hello", "pwd", "model saw this"]
    );

    // A shell a profile named says where its command ran, and the value
    // it reads when it runs none; what is copied carries no shell name.
    for (arguments, said) in [
        (
            json!({"command": "select 1\nfrom t"}),
            "db select 1         0.2s",
        ),
        (json!({"read": "out"}), "db read \"out\"       0.2s"),
    ] {
        let named = mirror(vec![
            started(1),
            call("db", arguments),
            tool_result(json!({"status": "exited", "exit_code": 0, "elapsed_ms": 200})),
        ]);
        let lines = Lines::new(&named, &env);
        let head = lines.head(&key, 24, true);

        assert_eq!(head[0].spans[0], Span::of(Style::Muted, "db "));
        assert_eq!(words(head), [said]);
        assert!(!lines.source(&key).starts_with("db"));
    }
}

/// All non-clean terminations remain visible, with their measured time when known.
#[test]
fn call_states() {
    let cases = [
        (json!({"status": "exited", "exit_code": 1}), "exit 1", 31),
        (json!({"status": "signaled", "signal": 9}), "signal 9", 31),
        (json!({"status": "timeout"}), "timeout", 31),
        (json!({"status": "cancelled"}), "cancelled", 31),
        (
            json!({"status": "skipped", "reason": "denied"}),
            "denied",
            31,
        ),
        (
            json!({"status": "skipped", "reason": "not_run"}),
            "not run",
            31,
        ),
        (
            json!({"status": "interrupted"}),
            "interrupted, may have run",
            31,
        ),
        (
            json!({"status": "exited", "exit_code": 0, "elapsed_ms": 62000}),
            "1m02s",
            38,
        ),
    ];

    for (facts, expected, pad) in cases {
        let rows = head(
            vec![
                started(1),
                call("shell", json!({"command": "ls"})),
                tool_result(facts),
            ],
            node(1, Part::Call(0)),
        );
        assert_eq!(rows[0], format!("ls{:>pad$}", expected));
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

        assert_eq!(
            words(lines.head(&key, 40, true)),
            [format!("ls{:>31}", expected)]
        );
        assert_eq!(words(lines.body(&key, 40)), ["outside workspace"]);
    }
}

/// Agent labels use the core's wording rather than a second action formatter.
#[test]
fn agent() {
    let rows = head(
        vec![
            started(1),
            call(
                "agent",
                json!({"action": "send", "name": "review", "prompt": "check this"}),
            ),
        ],
        node(1, Part::Call(0)),
    );
    assert_eq!(rows, ["review: check this"]);
}

/// A call to a child is named apart from a process, so a page can draw a
/// child's work as its own; a call that is no agent's stays a call.
#[test]
fn an_agent_call_is_its_own_kind() {
    let mirror = mirror(vec![
        started(1),
        call(
            "agent",
            json!({"action": "send", "name": "review", "prompt": "check this"}),
        ),
        call("shell", json!({"command": "ls"})),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    assert_eq!(lines.kind(&node(1, Part::Call(0))), "agent");
    assert_eq!(lines.kind(&node(2, Part::Call(0))), "call");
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
        words(lines.head(&node(1, Part::Failure), 40, true)),
        ["Overloaded · 503 · retried"]
    );
    assert_eq!(
        words(lines.body(&node(1, Part::Failure), 40)),
        ["try later"]
    );
    assert_eq!(
        words(lines.head(&node(3, Part::Failure), 40, true)),
        ["Network"]
    );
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
        words(lines.head(&node(2, Part::Edit), 40, true)),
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

/// Closed work counts failed results and thoughts.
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
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    assert_eq!(
        words(lines.head(&node(1, Part::Work(1)), 40, true)),
        ["2 calls · 1 failed"]
    );
    assert_eq!(
        words(lines.head(&node(6, Part::Work(0)), 40, true)),
        ["1 thought"]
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

    assert_eq!(
        words(lines.head(&key, 40, true)),
        ["2m 10s · 14:32 · $0.12"]
    );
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

/// Non-completed outcomes lead the footer; a response nobody priced is said
/// to be unknown, never given a bound or a dollar it did not have.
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
            words(lines.head(&key, 80, true)),
            [format!("{prefix} · 0s · 23:00 · 1 unknown")]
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

/// A failed turn's footer gives the reason beside the error's name when it is
/// short and one line, and the name alone when it is not.
#[test]
fn a_failed_footer_says_a_short_reason() {
    let key = Key::Footer(Id {
        seq: 0,
        part: Part::Turn,
    });
    let fits = "r".repeat(120);
    let over = "r".repeat(121);

    for (detail, said) in [
        (
            "KeyFailed: X is not set · exit: 1".to_owned(),
            "KeyFailed: X is not set".to_owned(),
        ),
        (format!("KeyFailed: {fits}"), format!("KeyFailed: {fits}")),
        (format!("KeyFailed: {over}"), "KeyFailed".into()),
        ("KeyFailed: one\ntwo".into(), "KeyFailed".into()),
        ("exit: 1".into(), "KeyFailed".into()),
    ] {
        let mirror = mirror(vec![
            started(1),
            json!({"type": "done", "turn": 1, "outcome": "failed",
                "failure": {"error": "KeyFailed", "detail": detail},
                "timing": {"total_ms": 0, "ended_unix_ms": 0, "by_phase": {}}}),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);

        let footer = words(lines.head(&key, 200, true)).concat();
        assert!(
            footer.starts_with(&format!("failed: {said} · 0s")),
            "{footer}"
        );
    }
}

/// Live reasoning, markdown and queued prompts borrow the mirror's current values.
#[test]
fn live_and_queued() {
    let mut mirror = mirror(vec![started(1), queued(8)]);
    mirror.apply(
        Event::Live(Live::Delta(Delta::Reasoning("consider".into()))),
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

    assert_eq!(
        words(lines.head(&Key::Thinking, 40, true)),
        ["thought · consider"]
    );
    assert_eq!(words(lines.body(&Key::Thinking, 40)), ["consider"]);
    assert_eq!(words(lines.head(&Key::Saying, 40, true)), ["answer"]);
    assert_eq!(
        words(lines.head(&Key::Queued(8), 40, true)),
        ["queued · wait"]
    );
    assert_eq!(
        words(lines.head(&Key::Queued(9), 40, true)),
        Vec::<String>::new()
    );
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
                .head(&block.key, width, true)
                .into_iter()
                .chain(lines.body(&block.key, width))
            {
                assert!(columns(&line.text()) <= width, "{width}: {:?}", line.text());
            }
        }
    }
}

/// A table is told by what stands between its cells: a `│` between two
/// columns and a rule between two rows, and nothing along its edges.
#[test]
fn a_table_is_drawn_with_no_frame_around_it() {
    let mirror = mirror(vec![
        started(1),
        answer("| name | value |\n| --- | --- |\n| alpha | 1 |\n| beta | 2 |"),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let table = words(lines.head(&node(1, Part::Text), 40, true));

    assert_eq!(
        table,
        [
            " name  │ value ",
            "───────┼───────",
            " alpha │ 1     ",
            "───────┼───────",
            " beta  │ 2     ",
        ]
    );
    for line in &table {
        for frame in ['┌', '┐', '└', '┘', '├', '┤', '┬', '┴'] {
            assert!(!line.contains(frame), "{line:?} carries {frame:?}");
        }
        assert!(
            !line.starts_with('│') && !line.ends_with('│'),
            "{line:?} is fenced by a │"
        );
    }
}

/// Known prices remain exact, and what nobody priced is counted beside them,
/// never folded in.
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
        words(lines.head(&key, 80, true)),
        ["0s · 00:00 · $0.12 · 1 unknown"]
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

    assert_eq!(words(lines.head(&key, 12, true)), ["abcdefg 0.2s"]);
    assert_eq!(
        words(lines.body(&key, 40)),
        [
            "needs consent",
            "request · abcdefghijklmnopqrstuvwxyz",
            "pwd",
            "model saw this"
        ]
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
    let rows = words(lines.head(&node(1, Part::Call(0)), 12, true));

    assert_eq!(rows, ["ls interrupt"]);
}

/// The whole session screen uses the one outline's folds, gaps and gutters.
#[test]
fn session_screen() {
    use lh_view::{outline::Outline, paint::paint};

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
    let screen = paint(&outline, 12, &[]);

    assert_eq!(
        words(screen.clone()),
        [
            "inspect",
            "",
            "▾ 2 calls",
            "  ▸ ls",
            "  ▸ pwd",
            "",
            "done",
            "",
            "▾ 0s · 00:00",
            "│ ended · 1970-01-01 00:00",
            "│ 0 in · 0 out · 0 cached",
            "",
        ]
    );
    assert_eq!(screen[6].spans.last().unwrap().style, Style::Strong);
    assert_eq!(screen[8].spans[0], Span::of(Style::Chrome, "▾ "));
    assert_eq!(screen[9].spans[0], Span::of(Style::Chrome, "│ "));
    assert_eq!(screen[10].spans[0], Span::of(Style::Chrome, "│ "));
    assert!(screen.iter().all(|line| !line.dim));
    assert!(
        screen[8..11]
            .iter()
            .all(|line| line.paper != Some(Style::Selection))
    );

    outline.lay(&blocks, &lines, 40, 3);
    assert_eq!(
        words(paint(&outline, 3, &[])),
        [
            "▾ 0s · 00:00",
            "│ ended · 1970-01-01 00:00",
            "│ 0 in · 0 out · 0 cached"
        ]
    );
}

/// Clipboard sources stay independent of display formatting.
mod source;

/// What each call's line says it was asked for.
mod calls {
    use super::*;

    /// The head and the copy of one recorded call at a width that keeps its facts.
    fn shown(records: Vec<serde_json::Value>, width: usize) -> (Vec<String>, String) {
        let mirror = mirror(records);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        (words(lines.head(&key, width, true)), lines.source(&key))
    }

    /// Every character rows say, spaces aside: a wrap point stands where a gap
    /// was or inside a long word, and takes nothing of what it broke.
    fn unwrapped(rows: &[String]) -> String {
        rows.concat().split_whitespace().collect()
    }

    /// A shell that runs no command names the value it reads, not only that it reads one.
    #[test]
    fn a_read_alone_names_the_value_it_reads() {
        let (head, source) = shown(
            vec![
                started(1),
                call("shell", json!({"read": "out"})),
                tool_result(json!({"status": "exited", "exit_code": 0})),
            ],
            40,
        );

        assert_eq!(head, ["read \"out\""]);
        assert_eq!(source, "read \"out\"\nmodel saw this");
    }

    /// A command that reads a value says so; the copy keeps the command whole.
    #[test]
    fn a_command_that_reads_a_value_shows_its_stdin() {
        let (head, source) = shown(
            vec![
                started(1),
                call(
                    "shell",
                    json!({"command": "printf first\nprintf second", "read": "out"}),
                ),
                tool_result(json!({"status": "exited", "exit_code": 0, "elapsed_ms": 200})),
            ],
            40,
        );

        assert_eq!(head, ["printf first < \"out\"                0.2s"]);
        assert_eq!(
            source,
            "printf first\nprintf second < \"out\"\nmodel saw this"
        );
    }

    /// Where the whole output goes, whether stdout is a file, and the time allowed all show.
    #[test]
    fn a_call_shows_where_its_output_goes_and_the_bounds_it_set() {
        for (arguments, expected) in [
            (
                json!({"command": "cargo test", "store": "log"}),
                "cargo test → \"log\"",
            ),
            (json!({"command": "shot", "view": true}), "shot · view"),
            (
                json!({"command": "sleep 60", "timeout": 30}),
                "sleep 60 · timeout 30s",
            ),
            (
                json!({"read": "out", "store": "copy"}),
                "read \"out\" → \"copy\"",
            ),
        ] {
            let (head, source) = shown(
                vec![
                    started(1),
                    call("shell", arguments),
                    tool_result(json!({"status": "exited", "exit_code": 0})),
                ],
                40,
            );

            assert_eq!(head, [expected]);
            assert_eq!(source, format!("{expected}\nmodel saw this"));
        }
    }

    /// An MCP call shows the arguments it sent, or the value it reads them from.
    #[test]
    fn an_mcp_call_shows_its_arguments_and_the_value_it_reads_them_from() {
        let (head, source) = shown(
            vec![
                started(1),
                call(
                    "mcp",
                    json!({"server": "docs", "tool": "find", "arguments": {"query": "x"}}),
                ),
                tool_result(json!({"status": "exited", "exit_code": 0})),
            ],
            40,
        );
        assert_eq!(head, ["docs find {\"query\":\"x\"}"]);
        assert_eq!(source, "docs find {\"query\":\"x\"}\nmodel saw this");

        let (head, _) = shown(
            vec![
                started(1),
                call(
                    "mcp",
                    json!({"server": "docs", "tool": "find", "from": "args.json",
                           "store": "res", "timeout": 45}),
                ),
                tool_result(json!({"status": "exited", "exit_code": 0})),
            ],
            60,
        );
        assert_eq!(head, ["docs find < \"args.json\" → \"res\" · timeout 45s"]);
    }

    /// A call that asks what a tool takes says so, beside its request and
    /// under it, as it says where its output goes.
    #[test]
    fn an_mcp_call_that_asks_for_a_schema_shows_it() {
        let (head, source) = shown(
            vec![
                started(1),
                call(
                    "mcp",
                    json!({"server": "docs", "tool": "find", "schema": true}),
                ),
                tool_result(json!({"status": "exited", "exit_code": 0})),
            ],
            40,
        );

        assert_eq!(head, ["docs find · schema"]);
        assert_eq!(source, "docs find · schema\nmodel saw this");

        // What the request holds below the row says it again, with the
        // schema the tool answered with.
        let mirror = mirror(vec![
            started(1),
            call(
                "mcp",
                json!({"server": "docs", "tool": "find", "schema": true}),
            ),
            tool_result(json!({"status": "exited", "exit_code": 0})),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);

        assert_eq!(
            words(lines.body(&node(1, Part::Call(0)), 40)),
            ["request · docs find · schema", "model saw this"]
        );
    }

    /// A child's send names what was added to its prompt.
    #[test]
    fn an_agent_send_shows_the_value_added_to_its_prompt() {
        let (head, source) = shown(
            vec![
                started(1),
                call(
                    "agent",
                    json!({"action": "send", "name": "review", "prompt": "check this", "attach": "notes.md"}),
                ),
                tool_result(json!({"status": "skipped", "reason": "not_run"})),
            ],
            50,
        );

        // What the log says of the child stands under what it was told to do.
        assert_eq!(head, ["review: check this < \"notes.md\"     not run"]);
        assert_eq!(source, "review: check this < \"notes.md\"\nmodel saw this");
    }

    /// A call still waiting for its result says what it asked for, and nothing it never got.
    #[test]
    fn a_requested_call_shows_its_request_before_any_result() {
        let mirror = mirror(vec![started(1), call("shell", json!({"read": "out"}))]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        assert_eq!(words(lines.head(&key, 40, true)), ["read \"out\""]);
        assert_eq!(words(lines.body(&key, 40)), ["request · read \"out\""]);
        assert_eq!(lines.source(&key), "read \"out\"");
    }

    /// A call no tool could read keeps the arguments the reply sent, shown unfolded.
    #[test]
    fn an_unreadable_call_shows_the_arguments_it_sent() {
        let mirror = mirror(vec![
            started(1),
            call("shell", json!({"timeout": 30})),
            tool_result(
                json!({"status": "skipped", "reason": "invalid", "error": "timeout needs command"}),
            ),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        assert_eq!(
            words(lines.head(&key, 40, true)),
            [format!("shell{:>28}", "not run")]
        );
        assert_eq!(
            words(lines.body(&key, 40)),
            ["request · {\"timeout\":30}", "model saw this"]
        );
        assert_eq!(lines.source(&key), "shell\nmodel saw this");
    }

    /// A head keeps one row: what a command holds past it is read under the
    /// head, wrapped, so no character of what a call runs is out of reach.
    #[test]
    fn a_command_the_head_clips_is_read_whole_under_it() {
        let command = "printf 'the whole of a command that runs past the one row a head keeps'";
        let mirror = mirror(vec![
            started(1),
            call("shell", json!({ "command": command })),
            tool_result(json!({"status": "exited", "exit_code": 0, "elapsed_ms": 200})),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));
        let width = 24;

        // The head is the one row it is, clipped where its room ends.
        let head = words(lines.head(&key, width, true));
        assert_eq!(head.len(), 1, "{head:?}");
        assert!(!head[0].contains(command), "{head:?}");

        let body = words(lines.body(&key, width));
        for row in &body {
            assert!(columns(row) <= width, "{row:?} runs past {width} columns");
        }
        assert_eq!(
            unwrapped(&body),
            unwrapped(&[format!("request · {command} model saw this")])
        );
    }

    /// What a row clips is no shell's alone: a server's name runs past it the
    /// same way, and is read whole under the head alike.
    #[test]
    fn a_request_the_head_clips_is_read_whole_under_it() {
        let server = "a-server-whose-name-runs-past-the-one-row-a-head-keeps";
        let mirror = mirror(vec![
            started(1),
            call("mcp", json!({ "server": server, "tool": "find" })),
            tool_result(json!({"status": "exited", "exit_code": 0})),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        assert_eq!(words(lines.head(&key, 24, true)), ["a-server-whose-name"]);
        assert_eq!(
            unwrapped(&words(lines.body(&key, 24))),
            unwrapped(&[format!("request · {server} find model saw this")])
        );
    }

    /// A stop names the child, and the row that clips the name is read whole
    /// under it as a command's is.
    #[test]
    fn a_stop_the_head_clips_names_the_child_under_it() {
        let name = "alpha-whose-name-runs-past";
        let mirror = mirror(vec![
            started(1),
            call("agent", json!({ "action": "stop", "name": name })),
            tool_result(json!({"status": "exited", "exit_code": 0})),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        let head = words(lines.head(&key, 24, true));
        assert_eq!(head.len(), 1, "{head:?}");
        assert!(head[0].starts_with("stop alpha"), "{head:?}");
        assert!(!head[0].contains(name), "{head:?}");
        assert_eq!(
            unwrapped(&words(lines.body(&key, 24))),
            unwrapped(&[format!("request · stop {name} model saw this")])
        );
    }

    /// A row a shell names is that much narrower for the command: one that
    /// fills the width alone does not fill the row, and is read under it.
    #[test]
    fn a_named_shells_row_is_as_narrow_as_the_name_it_draws() {
        let command = "x".repeat(20);
        let mirror = mirror(vec![
            started(1),
            call("db", json!({ "command": command })),
            tool_result(json!({"status": "exited", "exit_code": 0})),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        // `db ` takes three of the twenty columns and the time slot keeps
        // four more plus its gap, so the command is cut before either edge.
        assert_eq!(words(lines.head(&key, 20, true)), ["db xxxxxxxxxxxx"]);
        assert_eq!(
            unwrapped(&words(lines.body(&key, 20))),
            unwrapped(&[format!("request · {command} model saw this")])
        );
    }

    /// The row draws the escaped command, a tab taking four cells: what fits
    /// as the log has it does not fit as the row shows it.
    #[test]
    fn a_tabs_four_cells_count_in_the_row() {
        let mirror = mirror(vec![
            started(1),
            call("shell", json!({ "command": "printf\txyz" })),
            tool_result(json!({"status": "exited", "exit_code": 0})),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));
        let width = 16;

        assert_eq!(words(lines.head(&key, width, true)), ["printf    x"]);
        assert_eq!(
            unwrapped(&words(lines.body(&key, width))),
            unwrapped(&["request · printf\txyz model saw this".to_owned()])
        );
    }

    /// A row the request fills to its last column holds all of it: nothing
    /// under the head says it again.
    #[test]
    fn a_request_that_fills_its_row_exactly_is_not_said_again() {
        let command = "x".repeat(15);
        let mirror = mirror(vec![
            started(1),
            call("shell", json!({ "command": command })),
            tool_result(json!({"status": "exited", "exit_code": 0})),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        assert_eq!(words(lines.head(&key, 20, true)), [command]);
        assert_eq!(words(lines.body(&key, 20)), ["model saw this"]);
    }

    /// A surface with no width of its own is told where the detail carries
    /// the request, rather than reading the words it holds for it.
    #[test]
    fn a_detail_says_where_it_carries_the_request() {
        let long = "y".repeat(240);

        for (command, carried) in [
            ("ls -l", false),
            ("printf first\nprintf second", true),
            (long.as_str(), true),
        ] {
            let mirror = mirror(vec![
                started(1),
                call("shell", json!({ "command": command })),
                tool_result(json!({"status": "exited", "exit_code": 0})),
            ]);
            let env = Env::default();
            let lines = Lines::new(&mirror, &env);

            assert_eq!(lines.carried(&node(1, Part::Call(0))), carried, "{command}");
            // A block whose words are its own carries nothing.
            assert!(!lines.carried(&node(1, Part::User)), "{command}");
        }
    }

    /// A command the head holds whole is said once: nothing under the head
    /// says it again.
    #[test]
    fn a_command_the_head_holds_whole_is_not_said_again() {
        let mirror = mirror(vec![
            started(1),
            call("shell", json!({"command": "ls -l"})),
            tool_result(json!({"status": "exited", "exit_code": 0})),
        ]);
        let env = Env::default();
        let lines = Lines::new(&mirror, &env);
        let key = node(1, Part::Call(0));

        assert_eq!(words(lines.head(&key, 24, true)), ["ls -l"]);
        assert_eq!(words(lines.body(&key, 24)), ["model saw this"]);
    }
}

#[test]
fn sub_tenth_second_tool_times_are_absent() {
    let key = node(1, Part::Call(0));
    for ms in [0, 99, 100] {
        let view = head(
            vec![
                started(1),
                call("shell", json!({"command": "printf hello"})),
                tool_result(json!({"status": "exited", "exit_code": 0, "elapsed_ms": ms})),
            ],
            key,
        );

        assert!(!view[0].contains("0.0s"));
        assert_eq!(view[0].ends_with("0.1s"), ms == 100);
    }
}

#[test]
fn a_turn_shows_rates_when_known_and_falls_back_to_observed_first_output() {
    let key = Key::Footer(Id {
        seq: 0,
        part: Part::Turn,
    });
    let records = |details| vec![started(1), attempt(details), done(1)];
    let line = |details| head(records(details), key).join(" ");
    let ledger = |details| {
        let mirror = mirror(records(details));
        let env = Env::default();
        Lines::new(&mirror, &env).detail(&key)
    };

    // The footer line is the turn's end in one row: no rate in it, and the
    // rates in the ledger the person opens below it.
    let speeds = json!({
        "http_status": 200, "output_ms": [300, 1850],
        "timings": {"encode": {"tokens": 100, "ms": 250, "measured": false},
                    "decode": {"tokens": 60, "ms": 1000, "measured": false}},
    });
    let footer = line(speeds.clone());
    assert!(!footer.contains("tok/s"), "{footer}");
    assert!(!footer.contains("TTFT"), "{footer}");
    let facts = ledger(speeds);
    assert!(
        facts.contains("enc 400.0 tok/s · dec 60.0 tok/s"),
        "{facts}"
    );

    let measured = json!({
        "http_status": 200, "answer_ms": [300, 1300], "output_ms": [250, 1300],
        "usage": {"prompt_tokens": 100, "completion_tokens": 61, "reasoning_tokens": 0},
    });
    let footer = line(measured.clone());
    assert!(!footer.contains("tok/s"), "{footer}");
    assert!(!footer.contains("TTFT"), "{footer}");
    let facts = ledger(measured);
    assert!(facts.contains("dec 60.0 tok/s"), "{facts}");
    assert!(!facts.contains("enc "), "{facts}");

    // With no decode rate the first output stands in the footer, as it did,
    // and no speed is written anywhere.
    let buffered = json!({"http_status": 200, "output_ms": [237, 238]});
    let footer = line(buffered.clone());
    assert!(footer.contains("TTFT 237ms"), "{footer}");
    assert!(!footer.contains("tok/s"), "{footer}");
    assert!(!ledger(buffered).contains("tok/s"));
    assert!(!line(json!({"http_status": 200})).contains("TTFT"));
}

/// What is still arriving carries a mark of work still going, and it turns.
#[test]
fn reasoning_animates_until_the_owner_moves_on_to_the_message() {
    let mut mirror = mirror(vec![started(1), user("go")]);
    mirror.apply(
        Event::Live(Live::Delta(Delta::Reasoning("hm".into()))),
        None,
        0,
        0,
    );
    let env = Env::default();

    // No phase is reported: thinking is not active, so label settles to thought.
    assert_eq!(
        words(Lines::new(&mirror, &env).head(&Key::Thinking, 40, true)),
        ["thought · hm"]
    );

    mirror.apply(
        Event::Status {
            status: Some(lh_core::status::Status {
                phase: lh_core::status::Phase::Thinking,
                ..working()
            }),
            runtime: Default::default(),
        },
        None,
        0,
        0,
    );

    assert_eq!(
        words(
            Lines::new(&mirror, &env)
                .at(0)
                .head(&Key::Thinking, 40, true)
        ),
        ["thinking · hm"]
    );
    // A frame moves the shine across the words and never the words.
    assert!(shines(
        &Lines::new(&mirror, &env)
            .at(75)
            .head(&Key::Thinking, 40, true)[0]
    ));

    mirror.apply(
        Event::Status {
            status: Some(lh_core::status::Status {
                phase: lh_core::status::Phase::Generating,
                ..working()
            }),
            runtime: Default::default(),
        },
        None,
        0,
        0,
    );
    mirror.apply(
        Event::Live(Live::Delta(Delta::Text("so".into()))),
        None,
        0,
        0,
    );
    let settled = Lines::new(&mirror, &env)
        .at(0)
        .head(&Key::Thinking, 40, true);
    assert_eq!(words(settled.clone()), ["thought · hm"]);
    assert!(!shines(&settled[0]));

    // A message is a message: its own text carries no mark, and a prompt of
    // the person's never does.
    assert_eq!(
        words(Lines::new(&mirror, &env).at(0).head(&Key::Saying, 40, true)),
        ["so"]
    );
    assert_eq!(
        words(
            Lines::new(&mirror, &env)
                .at(0)
                .head(&node(1, Part::User), 40, true)
        ),
        ["go"]
    );

    // The owner went quiet: the mark goes with the work.
    mirror.apply(
        Event::Status {
            status: None,
            runtime: Default::default(),
        },
        None,
        0,
        0,
    );
    assert_eq!(
        words(
            Lines::new(&mirror, &env)
                .at(0)
                .head(&Key::Thinking, 40, true)
        ),
        ["thought · hm"]
    );
}

/// A reply's calls run one at a time: only the call a recorded decision let
/// run turns, and its result ends the mark.
#[test]
fn only_the_call_a_decision_let_run_shows_work_still_going() {
    let two = message(json!({
        "role": "assistant",
        "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "shell", "arguments": json!({"command": "ls"}).to_string()}},
            {"id": "b", "type": "function", "function": {"name": "shell", "arguments": json!({"command": "pwd"}).to_string()}},
        ],
    }));
    let replied = || vec![started(1), user("go"), two.clone()];
    let clean = |call: &str| {
        message(json!({
            "role": "tool", "tool_call_id": call, "content": "ok",
            "result": {"status": "exited", "exit_code": 0},
        }))
    };

    // The folded list, then each of its calls, at the first frame of the mark.
    let rows = |records: Vec<serde_json::Value>, owner: Option<lh_core::status::Status>| {
        let mut mirror = mirror(records);
        mirror.status = owner;
        let env = Env::default();
        let lines = Lines::new(&mirror, &env).at(0);
        let keys = [
            node(2, Part::Work(1)),
            node(2, Part::Call(0)),
            node(2, Part::Call(1)),
        ];

        keys.into_iter()
            .flat_map(|key| marked(lines.head(&key, 40, true)))
            .collect::<Vec<_>>()
    };

    let decided = || [replied(), vec![ruled("a", "allow", None)]].concat();

    // The owner reports no phase: nothing goes, whatever the log decided.
    assert_eq!(rows(decided(), None), ["2 calls", "ls", "pwd"]);

    // Neither call is decided yet: both wait, and neither shines.
    assert_eq!(rows(replied(), Some(working())), ["2 calls", "ls", "pwd"]);

    // The first is decided: it runs, and only its row and its list shine.
    assert_eq!(
        rows(decided(), Some(working())),
        ["2 calls ✦", "ls ✦", "pwd"]
    );

    // Its result lets the next be decided: the mark moves with the run.
    let next = || [decided(), vec![clean("a"), ruled("b", "allow", None)]].concat();

    assert_eq!(rows(next(), Some(working())), ["2 calls ✦", "ls", "pwd ✦"]);

    // The last result is here: the list owes nothing, and nothing shines.
    assert_eq!(
        rows([next(), vec![clean("b")]].concat(), Some(working())),
        ["2 calls", "ls", "pwd"]
    );
}

/// An ask is still while the person is asked, and shines once they allow it
/// once, without going on saying that it needs approval.
#[test]
fn an_ask_turns_only_once_the_person_allows_it() {
    let asked = |answer: Option<serde_json::Value>| {
        let mut records = vec![
            started(1),
            user("go"),
            call("shell", json!({"command": "ls"})),
        ];
        records.extend(answer);
        records
    };
    let env = Env::default();
    let key = node(2, Part::Call(0));

    // The approver holds the call: its row says what waits and nothing turns.
    let mut waiting = mirror(asked(Some(ruled("a", "ask", None))));
    waiting.status = Some(lh_core::status::Status {
        phase: lh_core::status::Phase::Approval,
        ..working()
    });
    waiting.question = Some(Question {
        call: "a".into(),
        loads: Vec::new(),
        why: "outside workspace".into(),
    });

    let held = Lines::new(&waiting, &env).at(0).head(&key, 40, true);
    assert_eq!(words(held.clone()), [format!("ls{:>31}", "needs approval")]);
    assert!(!shines(&held[0]));

    // Allowed once, it runs: the row stops asking, and its words shine.
    let mut allowed = mirror(asked(Some(ruled("a", "ask", Some("allow_once")))));
    allowed.status = Some(working());

    let running = Lines::new(&allowed, &env).at(0).head(&key, 40, true);
    assert_eq!(words(running.clone()), ["ls"]);
    assert!(shines(&running[0]));
}

/// A closed list counts a call that did not run apart from one that failed,
/// and says when the context inside it was made anew.
#[test]
fn a_closed_list_says_what_did_not_run_and_what_was_compacted() {
    let tool = |id: &str, facts: serde_json::Value| {
        message(json!({"role": "tool", "tool_call_id": id, "content": "said", "result": facts}))
    };
    let mirror = mirror(vec![
        started(1),
        calls(&["a", "b", "c"]),
        tool("a", json!({"status": "skipped", "reason": "denied"})),
        tool("b", json!({"status": "exited", "exit_code": 1})),
        tool("c", json!({"status": "skipped", "reason": "not_run"})),
        json!({"type": "edit", "kind": "compaction", "entries": []}),
        answer("done"),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let work = node(1, Part::Work(1));

    assert_eq!(
        words(lines.head(&work, 80, true)),
        ["3 calls · 1 failed · 1 denied · 1 not run · 1 compaction"]
    );
    // The stretch between two things the turn told holds the same work: the
    // compaction is a child of the action list, not a list of its own.
    assert_eq!(
        words(lines.head(
            &Key::Between(Id {
                seq: 1,
                part: Part::Work(1)
            }),
            80,
            true
        )),
        ["3 calls · 1 failed · 1 denied · 1 not run · 1 compaction"]
    );
}

/// A child call answers with a word of its own: nothing forked a process.
#[test]
fn an_agent_call_says_it_failed_in_words_of_its_own() {
    let mirror = mirror(vec![
        started(1),
        call(
            "agent",
            json!({"action": "send", "name": "review", "prompt": "check this"}),
        ),
        tool_result(json!({"status": "exited", "exit_code": 1, "elapsed_ms": 200})),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let key = node(1, Part::Call(0));

    // The child's own row says what became of it, and never an exit code.
    assert_eq!(
        words(lines.head(&key, 40, true)),
        ["review: check this         failed · 0.2s"]
    );
    assert_eq!(lines.statement(&key), "review: check this · failed · 0.2s");
}

/// A surface with no width of its own gets a block's statement and what it
/// holds below it, from the same facts a terminal row is made of.
#[test]
fn a_block_states_itself_and_holds_its_detail_without_a_width() {
    let mirror = mirror(vec![
        started(1),
        call("shell", json!({"command": "printf first\nprintf second"})),
        json!({"type": "policy", "tool_call_id": "a", "decision": "ask", "why": "outside workspace"}),
        tool_result(json!({"status": "exited", "exit_code": 1, "elapsed_ms": 200})),
        answer("done"),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let called = node(1, Part::Call(0));

    assert_eq!(lines.statement(&called), "printf first · exit 1 · 0.2s");
    assert_eq!(
        lines.detail(&called),
        "outside workspace\nrequest · printf first\nprintf second\nmodel saw this"
    );

    // What was said is its own words, and holds no statement above them.
    let said = node(4, Part::Text);
    assert_eq!(lines.statement(&said), "");
    assert_eq!(lines.detail(&said), "done");

    // The end of a turn is one row of facts, and its ledger below it.
    let footer = Key::Footer(Id {
        seq: 0,
        part: Part::Turn,
    });
    assert_eq!(lines.statement(&footer), "0s · 00:00");
    assert_eq!(
        lines.detail(&footer),
        "ended · 1970-01-01 00:00\n0 in · 0 out · 0 cached"
    );
}

#[test]
fn attached_media_files_render_labels_on_user_and_tool_blocks() {
    let media = json!({
        "type": "image/png",
        "bytes": 4096,
        "width": 1600,
        "height": 900,
        "sha256": "a".repeat(64),
        "name": "chart.png",
    });
    let tool_media = json!({
        "type": "application/pdf",
        "bytes": 3000,
        "sha256": "b".repeat(64),
    });
    let mirror = mirror(vec![
        started(1),
        json!({"type": "message", "message": {"role": "user", "content": "look", "files": [media]}}),
        call("shell", json!({"command": "cat doc.pdf", "view": true})),
        json!({
            "type": "message",
            "message": {
                "role": "tool",
                "tool_call_id": "a",
                "content": "exit 0",
                "result": {"status": "exited", "exit_code": 0},
                "files": [tool_media],
            }
        }),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    // User message renders Media::label() in both TUI head and Web detail.
    let user = node(1, Part::User);
    let head_text: Vec<_> = lines
        .head(&user, 80, true)
        .into_iter()
        .map(|l| l.text())
        .collect();
    assert!(
        head_text
            .iter()
            .any(|l| l == "attached · chart.png, image/png 1600x900, 4 KiB"),
        "{head_text:?}"
    );
    assert!(
        lines
            .detail(&user)
            .contains("attached · chart.png, image/png 1600x900, 4 KiB"),
        "{}",
        lines.detail(&user)
    );

    // Tool call renders Media::label() in both TUI body and Web detail.
    let called = node(2, Part::Call(0));
    let body_text: Vec<_> = lines
        .body(&called, 80)
        .into_iter()
        .map(|l| l.text())
        .collect();
    assert!(
        body_text
            .iter()
            .any(|l| l == "attached · application/pdf, 3 KiB"),
        "{body_text:?}"
    );
    assert!(
        lines
            .detail(&called)
            .contains("attached · application/pdf, 3 KiB"),
        "{}",
        lines.detail(&called)
    );
}

#[test]
fn a_block_holds_its_files_and_a_calls_output_where_it_is_not_text() {
    let media = json!({
        "type": "image/png", "bytes": 4096, "width": 1600, "height": 900,
        "sha256": "a".repeat(64), "name": "chart.png",
    });
    let value = |sha: &str, lines: Option<u64>| {
        let mut value = json!({"id": sha.repeat(64), "kind": "bytes", "bytes": 40});
        if let Some(lines) = lines {
            value["lines"] = json!(lines);
        }
        value
    };
    let result = |id: &str, value: serde_json::Value, files: serde_json::Value| {
        json!({
            "type": "message",
            "message": {
                "role": "tool", "tool_call_id": id, "content": "exit 0",
                "result": {"status": "exited", "exit_code": 0, "value": value},
                "files": files,
            }
        })
    };
    let calls = json!({
        "role": "assistant",
        "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"cat chart.png\",\"view\":true}"}},
            {"id": "b", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"zip -r - .\"}"}},
            {"id": "c", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"ls\"}"}},
        ],
    });
    let mirror = mirror(vec![
        started(1),
        json!({"type": "message", "message": {"role": "user", "content": "look", "files": [media]}}),
        message(calls),
        result("a", value("a", None), json!([media])),
        result("b", value("b", None), json!([])),
        result("c", value("c", Some(2)), json!([])),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    let shas = |key| -> Vec<String> {
        let held = lines.files(&key).into_iter().map(|held| match held {
            Held::File(media) => format!("file {}", &media.sha256()[..1]),
            Held::Output(value) => format!("output {}", &value.id.as_str()[..1]),
        });
        held.collect()
    };

    // What the person attached, and what a call showed the model, which is
    // its output too, so that is not said twice.
    assert_eq!(shas(node(1, Part::User)), ["file a"]);
    assert_eq!(shas(node(2, Part::Call(0))), ["file a"]);

    // Output that is not text is a file to open; text is the block's words.
    assert_eq!(shas(node(2, Part::Call(1))), ["output b"]);
    assert!(shas(node(2, Part::Call(2))).is_empty());
}

#[test]
fn blank_shell_command_falls_back_to_tool_name_without_leading_separator() {
    let mirror = mirror(vec![
        started(1),
        message(json!({
            "role": "assistant",
            "tool_calls": [
                {
                    "id": "a",
                    "type": "function",
                    "function": {"name": "shell", "arguments": "{\"command\":\"   \n  \"}"}
                },
                {
                    "id": "b",
                    "type": "function",
                    "function": {"name": "box", "arguments": "{\"command\":\"   \"}"}
                }
            ]
        })),
        message(json!({
            "role": "tool",
            "tool_call_id": "a",
            "content": "err",
            "result": {"status": "exited", "exit_code": 1}
        })),
        message(json!({
            "role": "tool",
            "tool_call_id": "b",
            "content": "",
            "result": {"status": "exited", "exit_code": 0}
        })),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    let default_shell = node(1, Part::Call(0));
    assert_eq!(lines.statement(&default_shell), "shell · exit 1");
    assert_eq!(lines.head(&default_shell, 40, true).len(), 1);
    assert!(
        lines.head(&default_shell, 40, true)[0]
            .text()
            .starts_with("shell")
    );

    let named_shell = node(1, Part::Call(1));
    assert_eq!(lines.statement(&named_shell), "box");
    assert_eq!(lines.head(&named_shell, 40, true)[0].text(), "box");
}

#[test]
fn call_header_clipping_is_monotonic_and_preserves_wide_leading_graphemes() {
    let mirror = mirror(vec![
        started(1),
        message(json!({
            "role": "assistant",
            "tool_calls": [
                {
                    "id": "a",
                    "type": "function",
                    "function": {"name": "shell", "arguments": "{\"command\":\"cargo test --workspace\"}"}
                },
                {
                    "id": "b",
                    "type": "function",
                    "function": {"name": "shell", "arguments": "{\"command\":\"日本語コマンド\"}"}
                }
            ]
        })),
        message(json!({
            "role": "tool",
            "tool_call_id": "a",
            "content": "",
            "result": {"status": "interrupted", "elapsed_ms": 1200}
        })),
        message(json!({
            "role": "tool",
            "tool_call_id": "b",
            "content": "",
            "result": {"status": "interrupted", "elapsed_ms": 1200}
        })),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);

    // Facts are "interrupted, may have run · 1.2s" (32 cols).
    // At width = 34 (fact_width + 2), the ASCII command must not collapse to 1 col,
    // and the wide-character command must still render its leading grapheme.
    let ascii = lines.head(&node(1, Part::Call(0)), 34, true);
    assert_eq!(ascii.len(), 1);
    assert!(
        ascii[0].text().starts_with("cargo test"),
        "command collapsed at width 34: {:?}",
        ascii[0].text()
    );

    let wide = lines.head(&node(1, Part::Call(1)), 34, true);
    assert_eq!(wide.len(), 1);
    assert!(
        wide[0].text().starts_with("日本語"),
        "wide command dropped at width 34: {:?}",
        wide[0].text()
    );
}

#[test]
fn open_multiline_agent_send_keeps_attach_and_store_on_the_header_line() {
    let mirror = mirror(vec![
        started(1),
        call(
            "agent",
            json!({
                "action": "send",
                "name": "review",
                "profile": "fast",
                "prompt": "first line\nsecond line",
                "attach": "diff"
            }),
        ),
        tool_result(json!({"status": "exited", "exit_code": 0})),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let body: Vec<_> = lines
        .body(&node(1, Part::Call(0)), 80)
        .into_iter()
        .map(|line| line.text())
        .collect();

    assert_eq!(body[0], "request · review (fast) < \"diff\"");
    assert_eq!(body[1], "first line");
    assert_eq!(body[2], "second line");
}

/// The words of each row, marked where the shine is on it: the mark of work
/// still going is a style of the row, not a glyph added to it.
fn marked(lines: Vec<Line>) -> Vec<String> {
    lines
        .into_iter()
        .map(|line| match shines(&line) {
            true => format!("{} ✦", line.text()),
            false => line.text(),
        })
        .collect()
}

/// The display columns `line` draws in `style`.
fn styled_at(line: &Line, style: Style) -> Vec<usize> {
    let mut at = 0;
    let mut covered = Vec::new();

    for span in &line.spans {
        let cells = columns(&span.text);
        if span.style == style {
            covered.extend(at..at + cells);
        }
        at += cells;
    }
    covered
}

/// Whether the shine owns every word of `line`.
fn shines(line: &Line) -> bool {
    line.spans.iter().all(|span| {
        matches!(
            span.style,
            Style::ShineBase | Style::ShineEdge | Style::ShineCore
        )
    })
}

/// A session thinking `reasoning` out: what the owner has said of it so far,
/// and the phase that says it is still being written.
fn thinking(reasoning: &str) -> lh_client::mirror::Mirror {
    let mut mirror = mirror(vec![started(1), user("go")]);

    mirror.apply(
        Event::Live(Live::Delta(Delta::Reasoning(reasoning.into()))),
        None,
        0,
        0,
    );
    mirror.apply(
        Event::Status {
            status: Some(lh_core::status::Status {
                phase: lh_core::status::Phase::Thinking,
                ..working()
            }),
            runtime: Default::default(),
        },
        None,
        0,
        0,
    );

    mirror
}

/// The columns a crown standing at `crown` covers with its edge: the two
/// either side of it that the row `cells` wide has.
fn edges(crown: usize, cells: usize) -> Vec<usize> {
    (crown.saturating_sub(2)..crown.saturating_add(3))
        .filter(|at| *at != crown && *at < cells)
        .collect()
}

/// Work still going shines across a header's own words rather than beside
/// them: no glyph is added to them, no cell either, and the light is somewhere
/// else half a second on. Its crown is one cell, an edge two either side of
/// it, and the words it leaves are the base it comes back to.
#[test]
fn a_header_whose_work_goes_shines_and_the_light_moves() {
    // A thought whose first line has ended: the words of its head are whole,
    // so the light is the row's own to be crossed.
    let mirror = thinking("hm\nafter the first line");
    let env = Env::default();
    let at = |now_ms: u64| {
        Lines::new(&mirror, &env)
            .at(now_ms)
            .head(&Key::Thinking, 40, true)
    };

    let (start, half, whole) = (at(0), at(500), at(1_850));
    let row = &start[0];

    // The words of a shining header are the words of a settled one: the mark
    // costs no cell, and no frame of an animation stands beside them. The
    // live thought's time stands at the right, past the words.
    assert_eq!(words(start.clone()), ["thinking · hm"]);
    assert!(
        half[0].text().starts_with("thinking · hm"),
        "{:?}",
        half[0].text()
    );
    assert!(half[0].text().ends_with("0.5s"), "{:?}", half[0].text());
    assert_eq!(columns(&row.text()), 13);

    // The light moves a cell a frame: ten cells in half a second, whatever
    // the row is long, and a whole period (its 13 cells and 24 more) brings
    // it round to where it began.
    assert_eq!(styled_at(row, Style::ShineCore), [0]);
    assert_eq!(styled_at(&half[0], Style::ShineCore), [10]);
    assert_eq!(styled_at(&whole[0], Style::ShineCore), [0]);

    // Its edge is the two columns either side of the crown, and everything
    // the light leaves is the base the words keep while the work goes.
    assert_eq!(styled_at(row, Style::ShineEdge), edges(0, 13));
    assert_eq!(styled_at(&half[0], Style::ShineEdge), edges(10, 13));
    assert!(shines(row));
    assert_eq!(columns(&half[0].text()), 40);

    // What a block says under its header is its own: the shine is no mark of
    // a body.
    let body = Lines::new(&mirror, &env).at(0).body(&Key::Thinking, 40);
    assert!(!body.iter().any(shines));
}

/// A header whose words are still being written holds the light on the last
/// cell they have reached — the front the reveal draws them up to — and gives
/// the row back to it once they fill the row or the first line ends.
#[test]
fn a_header_still_being_written_holds_the_light_at_the_front_of_its_words() {
    let mut mirror = thinking("hm");
    let env = Env::default();
    let row = |mirror: &lh_client::mirror::Mirror, at: u64, arriving: Option<u64>, width: usize| {
        let mut head =
            Lines::new(mirror, &env)
                .at(at)
                .arriving(arriving)
                .head(&Key::Thinking, width, true);

        head.remove(0)
    };

    // "thinking · hm" is thirteen cells, and the row holds forty of them: the
    // crown stands on the last cell the reveal has shown, from the first frame
    // of the arrival to the last, and a pause of any length says nothing.
    let held = row(&mirror, 0, Some(600), 40);
    assert_eq!(styled_at(&held, Style::ShineCore), [12]);
    assert_eq!(styled_at(&held, Style::ShineEdge), [10, 11]);

    for at in [150, 300, 599] {
        let later = row(&mirror, at, Some(600), 40);
        assert_eq!(styled_at(&later, Style::ShineCore), [12], "{at}");
        assert_eq!(styled_at(&later, Style::ShineEdge), [10, 11], "{at}");
    }

    // A reveal with nothing left to show leaves the crown where it was held,
    // though the thought's clock still names later tenths.
    let settled = row(&mirror, 5_000, None, 40);
    assert_eq!(styled_at(&settled, Style::ShineCore), [12]);
    assert_eq!(styled_at(&settled, Style::ShineEdge), [10, 11]);
    assert!(settled.text().ends_with("5s"), "{:?}", settled.text());

    // Words that fill the room left for them (the words, a gap and the time
    // slot) are crossed again, one cell a frame.
    let full = row(&mirror, 0, Some(600), 18);
    assert_eq!(styled_at(&full, Style::ShineCore), [0]);
    assert_eq!(
        styled_at(&row(&mirror, 350, Some(600), 18), Style::ShineCore),
        [7]
    );

    // And a first line that has ended is words whole: the light crosses the
    // row it was held on, from the cell it was let go on.
    mirror.apply(
        Event::Live(Live::Delta(Delta::Reasoning("\nand a second".into()))),
        None,
        0,
        0,
    );
    let ended = row(&mirror, 350, Some(600), 40);
    assert!(
        ended.text().starts_with("thinking · hm"),
        "{:?}",
        ended.text()
    );
    assert!(ended.text().ends_with("0.3s"), "{:?}", ended.text());
    assert!(!ended.text().contains("and a second"), "{:?}", ended.text());
    assert_eq!(
        styled_at(&ended, Style::ShineCore),
        [7],
        "not the front it was held at"
    );
}

/// A block whose work is done wears no shine: its header is the words it was
/// written as.
#[test]
fn a_block_whose_work_is_done_wears_no_shine() {
    let env = Env::default();
    let records = || {
        vec![
            started(1),
            user("go"),
            call("shell", json!({"command": "ls"})),
            ruled("a", "allow", None),
        ]
    };
    let key = node(2, Part::Call(0));

    // Allowed, the call runs, and its header shines.
    let mut running = mirror(records());
    running.status = Some(working());
    assert!(Lines::new(&running, &env).active(&key));
    assert!(shines(
        &Lines::new(&running, &env).at(0).head(&key, 40, true)[0]
    ));

    // Its result is here: the row says what it did, and says it the same on
    // any frame, with no shine left on it.
    let failed = message(json!({
        "role": "tool", "tool_call_id": "a", "content": "no",
        "result": {"status": "exited", "exit_code": 1},
    }));
    let mut done = mirror([records(), vec![failed]].concat());
    done.status = Some(working());
    let settled = |now_ms: u64| words(Lines::new(&done, &env).at(now_ms).head(&key, 40, true));
    let row = &Lines::new(&done, &env).at(0).head(&key, 40, true)[0];

    assert!(!Lines::new(&done, &env).active(&key));
    assert_eq!(settled(0), settled(1_200));
    assert!(settled(0)[0].ends_with("exit 1"));
    assert!(!shines(row));
    assert!(row.spans.iter().any(|span| span.style == Style::Muted));
}

/// The keys the layout draws moving, in reading order: the row's words carry
/// the mark of work that is not done, and only the blocks the person can see
/// are laid out at all.
fn moving(outline: &Outline<Key, Line>) -> Vec<Key> {
    let mut keys: Vec<Key> = outline
        .rows()
        .iter()
        .filter(|row| row.part == Place::Head(0))
        .filter(|row| row.line().is_some_and(shines))
        .filter_map(|row| row.key)
        .collect();
    keys.dedup();
    keys
}

/// A layout of `mirror` at `zoom`, one screen wide enough for the whole turn.
fn laid(mirror: &lh_client::mirror::Mirror, zoom: Zoom) -> Outline<Key, Line> {
    let env = Env::default();
    let shown = page::Shown::whole(mirror);
    let blocks = page::blocks_at(mirror, zoom, 0, &shown);
    let content = Lines::new(mirror, &env).at(0).showing(shown);
    let mut outline = Outline::default();
    outline.lay(&blocks, &content, 80, 24);
    outline
}

/// One mover per chain: a collapsed list shines on behalf of the call it
/// holds, and the moment it opens that call shines and the list goes still.
#[test]
fn one_block_of_a_chain_moves_and_the_list_leaves_it_to_the_call() {
    // Two calls, the first answered and the second still owed a result: the
    // stretch is one list, and it is going because the second call is.
    let mut mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a", "b"]),
        ruled("a", "allow", None),
        ruled("b", "allow", None),
        result("a"),
    ]);
    mirror.status = Some(working());
    let list = node(2, Part::Work(1));
    let second = node(2, Part::Call(1));
    let env = Env::default();
    let lines = Lines::new(&mirror, &env).at(0);

    // The list and the call it holds are both going; which of them moves is
    // the layout's to say, not theirs.
    assert!(lines.active(&list) && lines.active(&second));

    // Closed, the list stands for what it hides, and the call is not drawn.
    assert_eq!(moving(&laid(&mirror, Zoom::Story)), [list]);

    // Open, the call that has the work shines and the list over it is still.
    assert_eq!(moving(&laid(&mirror, Zoom::Steps)), [second]);
}

/// The person's own fold moves the mark with what it hides: the list they
/// close takes the motion over from the call, without either block changing
/// a word.
#[test]
fn a_fold_the_person_makes_moves_the_mark_to_the_block_that_shows_it() {
    let mut mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a", "b"]),
        ruled("a", "allow", None),
        ruled("b", "allow", None),
        result("a"),
    ]);
    mirror.status = Some(working());
    let list = node(2, Part::Work(1));
    let second = node(2, Part::Call(1));
    let env = Env::default();
    let shown = page::Shown::whole(&mirror);
    let blocks = page::blocks_at(&mirror, Zoom::Steps, 0, &shown);
    let content = Lines::new(&mirror, &env).at(0).showing(shown);
    let mut outline = Outline::default();

    outline.lay(&blocks, &content, 80, 24);
    assert_eq!(moving(&outline), [second]);

    // Folded by hand, the same blocks lay out again: the words of both are
    // the ones they already had, and the mark is on the list alone.
    outline.toggle(list);
    outline.lay(&blocks, &content, 80, 24);
    assert_eq!(moving(&outline), [list]);
}

/// Work sent to a child is work still going: it shines like any other, and a
/// list that holds one shines for it.
#[test]
fn work_sent_to_a_child_shines_like_any_other() {
    let mut patient = mirror(vec![
        started(1),
        user("go"),
        call(
            "agent",
            json!({"action": "send", "name": "review", "prompt": "waiting"}),
        ),
        ruled("a", "allow", None),
    ]);
    patient.status = Some(working());
    let env = Env::default();
    let key = node(2, Part::Call(0));
    let lines = Lines::new(&patient, &env).at(0);

    // The log states the call itself: a child send the gate let run.
    assert!(lines.active(&key));

    let at = |now_ms: u64| {
        Lines::new(&patient, &env)
            .at(now_ms)
            .head(&key, 40, true)
            .remove(0)
    };
    let (start, later) = (at(0), at(500));
    let cells = columns(&start.text());

    // The words are the block's own on every frame, and the row wears the
    // light the one speed every row is crossed at.
    assert_eq!(words(vec![start.clone()]), ["review: waiting"]);
    assert_eq!(columns(&later.text()), cells);
    assert_eq!(styled_at(&start, Style::ShineCore), [0]);
    assert_eq!(styled_at(&later, Style::ShineCore), [10]);
    assert_eq!(
        styled_at(&start, Style::ShineBase),
        (3..cells).collect::<Vec<_>>()
    );

    // A call whose work goes wears the same mark in the same place.
    let mut going = mirror(vec![
        started(1),
        user("go"),
        call(
            "agent",
            json!({"action": "send", "name": "review", "prompt": "working"}),
        ),
        ruled("a", "allow", None),
    ]);
    going.status = Some(working());

    let going = Lines::new(&going, &env)
        .at(500)
        .head(&key, 40, true)
        .remove(0);
    let patient = Lines::new(&patient, &env)
        .at(500)
        .head(&key, 40, true)
        .remove(0);

    assert_eq!(
        styled_at(&going, Style::ShineCore),
        styled_at(&patient, Style::ShineCore),
        "the same light, at the same cell, on the same frame"
    );
}

/// A list stands for what it holds: it shines while any call in it is going,
/// and a call that sends is a call that goes.
#[test]
fn a_list_shines_for_the_work_it_holds() {
    let mut patiently = mirror(vec![
        started(1),
        user("go"),
        message(json!({
            "role": "assistant",
            "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "agent", "arguments": json!({"action": "send", "name": "a", "prompt": "look"}).to_string()}},
                {"id": "b", "type": "function", "function": {"name": "agent", "arguments": json!({"action": "send", "name": "b", "prompt": "look too"}).to_string()}},
            ],
        })),
        ruled("a", "allow", None),
        ruled("b", "allow", None),
    ]);
    patiently.status = Some(working());

    let list = node(2, Part::Work(1));
    assert!(Lines::new(&patiently, &Env::default()).active(&list));

    // One of the two still works: the list shines until that call is done.
    let mut busy = mirror(vec![
        started(1),
        user("go"),
        message(json!({
            "role": "assistant",
            "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "agent", "arguments": json!({"action": "send", "name": "a", "prompt": "look"}).to_string()}},
                {"id": "b", "type": "function", "function": {"name": "shell", "arguments": json!({"command": "ls"}).to_string()}},
            ],
        })),
        ruled("a", "allow", None),
        ruled("b", "allow", None),
    ]);
    busy.status = Some(working());

    assert!(Lines::new(&busy, &Env::default()).active(&list));
}

/// A call that waits on the person, and one that failed, stand still: no
/// frame of a motion is on either, whatever the clock says.
#[test]
fn a_call_that_waits_on_the_person_does_not_move() {
    let env = Env::default();
    let key = node(2, Part::Call(0));

    // The log let a call run, and the person is asked about it: while the
    // answer is missing the session gets on with nothing, so its rows stand
    // still on every frame, and the row says what it waits for.
    let mut asked = mirror(vec![
        started(1),
        user("go"),
        call(
            "agent",
            json!({"action": "send", "name": "review", "prompt": "look"}),
        ),
        ruled("a", "allow", None),
    ]);
    asked.status = Some(working());
    asked.question = Some(Question {
        call: "a".into(),
        loads: Vec::new(),
        why: "outside workspace".into(),
    });

    let lines = Lines::new(&asked, &env).at(0);
    assert!(!lines.active(&key));

    let held = lines.head(&key, 40, true);
    assert!(!held.iter().any(shines));

    // The words are the call's own, and no frame of a motion is among them.
    assert_eq!(words(held), ["review: look"]);

    // A call the log asks the person about, with no answer yet, is not one
    // that runs: nothing of it is coming to move.
    let mut asking = mirror(vec![
        started(1),
        user("go"),
        call(
            "agent",
            json!({"action": "send", "name": "review", "prompt": "look"}),
        ),
        ruled("a", "ask", None),
    ]);
    asking.status = Some(working());

    let lines = Lines::new(&asking, &env).at(0);
    assert!(!lines.active(&key));
    assert!(!lines.head(&key, 40, true).iter().any(shines));

    // A call that failed ended; nothing of it is still coming.
    let mut failed = mirror(vec![
        started(1),
        user("go"),
        call("shell", json!({"command": "ls"})),
        ruled("a", "allow", None),
        tool_result(json!({"status": "interrupted"})),
    ]);
    failed.status = Some(working());

    let lines = Lines::new(&failed, &env).at(0);
    assert!(!lines.active(&key));
    assert!(!lines.head(&key, 40, true).iter().any(shines));
}
