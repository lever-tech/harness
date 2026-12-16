//! Which blocks a session is, from a log written by hand.
use super::common::*;
use lh_core::status::{Phase, Status};
use lh_front::{Line, width::columns};
use lh_session::{
    client::Mirror,
    history::Part,
    machine::{Delta, Live},
    protocol::Event,
    record::Record,
};
use lh_view::{
    outline::{Content, Shape},
    page::{
        self, Key, Zoom,
        lines::{Env, Lines},
    },
};
use serde_json::json;
use std::sync::Arc;

/// One line per block: its depth, its shape, what it is.
fn outline(mirror: &Mirror) -> Vec<String> {
    zoomed(mirror, Zoom::Steps)
}

fn zoomed(mirror: &Mirror, zoom: Zoom) -> Vec<String> {
    (page::blocks(mirror, zoom).iter())
        .map(|block| {
            let shape = match block.shape {
                Shape::Plain => "plain",
                Shape::Leaf { open: false } => "leaf",
                Shape::Leaf { open: true } => "leaf open",
                Shape::Group { open: false } => "group closed",
                Shape::Group { open: true } => "group",
            };
            let what = match block.key {
                Key::Node(id) => match id.part {
                    Part::User => "prompt".into(),
                    Part::Work(_) => "work".into(),
                    Part::Call(index) => format!("call {} of {}", index, id.seq),
                    Part::Text => "text".into(),
                    other => format!("{other:?}").to_lowercase(),
                },
                Key::Footer(_) => "footer".into(),
                Key::Thinking => "thinking".into(),
                Key::Calling => "calling".into(),
                Key::Saying => "saying".into(),
                Key::Queued(id) => format!("queued {id}"),
                Key::Between(id) => format!("between, from {}", id.seq),
            };

            format!("{}{shape}: {what}", "  ".repeat(block.depth))
        })
        .collect()
}

#[test]
fn a_lone_call_is_a_list_of_one_and_so_are_several() {
    let mut mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a"]),
        result("a"),
        answer("one done"),
        calls(&["b", "c"]),
        result("b"),
        result("c"),
        calls(&["d"]),
    ]);

    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "group: work",
            "  leaf: call 0 of 2",
            "plain: text",
            "group: work",
            "  leaf: call 0 of 5",
            "  leaf: call 1 of 5",
            "  leaf: call 0 of 8",
        ]
    );

    // A block's stamp moves when its lines would: here, the call's result,
    // which lands in the list that holds the call, found by its key.
    let list = node(5, Part::Work(1));
    let stamp = |mirror: &Mirror| stamp_at(mirror, list, 0);
    let before = stamp(&mirror);

    let result: Record = serde_json::from_value(result("d")).unwrap();
    mirror.apply(
        Event::Record {
            seq: 9,
            record: Arc::new(result),
        },
        None,
        0,
        0,
    );
    assert_ne!(stamp(&mirror), before);
}

#[test]
fn a_rewind_draws_only_the_path_the_conversation_is_on() {
    let mirror = mirror(vec![
        started(1),
        user("go"),
        answer("done"),
        done(1),
        started(2),
        user("more"),
        answer("more done"),
        done(2),
        json!({"type": "rewind", "to": 3}),
    ]);

    // The turn it went back to is whole, and the branch it left is nowhere.
    assert_eq!(
        outline(&mirror),
        ["plain: prompt", "plain: text", "leaf: footer"]
    );

    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let kinds: Vec<&str> = (page::blocks(&mirror, Zoom::Steps).iter())
        .map(|block| lines.kind(&block.key))
        .collect();

    assert!(!kinds.contains(&"rewound"), "{kinds:?}");
}

#[test]
fn what_is_no_record_yet_comes_last() {
    let mut mirror = mirror(vec![started(1), user("go"), queued(1), queued(2)]);

    for delta in [Delta::Reasoning("hm".into()), Delta::Text("so".into())] {
        mirror.apply(Event::Live(Live::Delta(delta)), None, 0, 0);
    }

    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "leaf: thinking",
            "plain: saying",
            "plain: queued 1",
            "plain: queued 2",
        ]
    );
}

/// A turn that said, did, said, did and answered; then one that still runs.
fn told_and_done() -> Mirror {
    mirror(vec![
        started(1),
        user("go"),
        answer("let me look"),
        calls(&["a", "b"]),
        result("a"),
        result("b"),
        answer("one more"),
        calls(&["c"]),
        result("c"),
        answer("all done"),
        done(1),
        started(2),
        user("again"),
        calls(&["d"]),
        result("d"),
        answer("so far"),
    ])
}

#[test]
fn every_message_stands_in_the_story_and_the_rest_is_one_closed_list_each() {
    let mirror = told_and_done();

    assert_eq!(
        zoomed(&mirror, Zoom::Story),
        [
            "plain: prompt",
            "plain: text",
            "group closed: work",
            "  leaf: call 0 of 3",
            "  leaf: call 1 of 3",
            "plain: text",
            "group closed: work",
            "  leaf: call 0 of 7",
            "plain: text",
            "leaf: footer",
            // A turn that still runs has said what it said: each message of
            // its is a message here too.
            "plain: prompt",
            "group closed: work",
            "  leaf: call 0 of 13",
            "plain: text",
        ]
    );
}

#[test]
fn a_turn_stopped_short_keeps_every_message_it_showed() {
    let mirror = mirror(vec![
        started(1),
        user("go"),
        answer("let me look"),
        calls(&["a"]),
        result("a"),
        answer("and this"),
        calls(&["b", "c"]),
        result("b"),
        result("c"),
        json!({
            "type": "done",
            "turn": 1,
            "outcome": "cancelled",
            "timing": {"total_ms": 0, "ended_unix_ms": 0, "by_phase": {}},
        }),
    ]);

    assert_eq!(
        zoomed(&mirror, Zoom::Story),
        [
            "plain: prompt",
            "plain: text",
            "group closed: work",
            "  leaf: call 0 of 3",
            "plain: text",
            "group closed: work",
            "  leaf: call 0 of 6",
            "  leaf: call 1 of 6",
            "leaf: footer",
        ]
    );

    // Steps shows the same messages, and the calls between them.
    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "plain: text",
            "group: work",
            "  leaf: call 0 of 3",
            "plain: text",
            "group: work",
            "  leaf: call 0 of 6",
            "  leaf: call 1 of 6",
            "leaf: footer",
        ]
    );
}

/// A lone call of a turn is a group like any other, with its head `1 call`:
/// closed in the Story, and opened by the Steps, where its leaf shows.
#[test]
fn a_recorded_lone_call_is_a_group_of_one_that_folds() {
    let mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a"]),
        tool_result(json!({"status": "exited", "exit_code": 0})),
        answer("done"),
        done(1),
    ]);

    assert_eq!(
        zoomed(&mirror, Zoom::Story),
        [
            "plain: prompt",
            "group closed: work",
            "  leaf: call 0 of 2",
            "plain: text",
            "leaf: footer",
        ]
    );
    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "group: work",
            "  leaf: call 0 of 2",
            "plain: text",
            "leaf: footer",
        ]
    );

    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    assert_eq!(
        words(lines.head(&node(2, Part::Work(1)), 40, true)),
        ["1 call"]
    );
}

/// A call that is arriving with nothing recorded before it is no group: it is
/// a call of the reply being written, and stands as it did.
#[test]
fn an_arriving_call_with_nothing_recorded_stands_for_itself() {
    let mut mirror = mirror(vec![started(1), user("go")]);
    mirror.apply(phase_status(Phase::Generating), None, 0, 0);
    mirror.apply(
        Event::Live(Live::Delta(Delta::Call(Some("shell".into())))),
        None,
        0,
        0,
    );

    assert_eq!(
        zoomed(&mirror, Zoom::Story),
        ["plain: prompt", "plain: calling"]
    );
    assert_eq!(outline(&mirror), ["plain: prompt", "plain: calling"]);
}

/// A lone thought of a turn is no call, so it stands for itself, as it did,
/// with no group over it in any zoom.
#[test]
fn a_lone_thought_stands_for_itself_and_is_no_group() {
    let mirror = mirror(vec![
        started(1),
        user("go"),
        message(json!({"role": "assistant", "reasoning": "hm"})),
        answer("done"),
        done(1),
    ]);

    assert_eq!(
        zoomed(&mirror, Zoom::Story),
        [
            "plain: prompt",
            "leaf: thought",
            "plain: text",
            "leaf: footer"
        ]
    );
    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "leaf: thought",
            "plain: text",
            "leaf: footer"
        ]
    );
}

#[test]
fn in_the_story_a_lone_call_is_a_closed_list_of_one() {
    let mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a"]),
        result("a"),
        answer("done"),
        done(1),
        started(2),
        user("more"),
        calls(&["b", "c"]),
        result("b"),
        result("c"),
        answer("done"),
        done(2),
    ]);

    assert_eq!(
        zoomed(&mirror, Zoom::Story),
        [
            "plain: prompt",
            "group closed: work",
            "  leaf: call 0 of 2",
            "plain: text",
            "leaf: footer",
            "plain: prompt",
            "group closed: work",
            "  leaf: call 0 of 8",
            "  leaf: call 1 of 8",
            "plain: text",
            "leaf: footer",
        ]
    );
}

#[test]
fn everything_opens_every_fold_and_the_steps_only_the_lists() {
    let mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a", "b"]),
        result("a"),
        result("b"),
        answer("done"),
        done(1),
    ]);

    assert_eq!(
        zoomed(&mirror, Zoom::All),
        [
            "plain: prompt",
            "group: work",
            "  leaf open: call 0 of 2",
            "  leaf open: call 1 of 2",
            "plain: text",
            "leaf open: footer",
        ]
    );
    assert_eq!(
        zoomed(&mirror, Zoom::Steps),
        [
            "plain: prompt",
            "group: work",
            "  leaf: call 0 of 2",
            "  leaf: call 1 of 2",
            "plain: text",
            "leaf: footer",
        ]
    );
}

#[test]
fn what_is_no_record_yet_stands_where_its_record_will() {
    // A turn that did two calls and goes on thinking.
    let mut mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a", "b"]),
        result("a"),
        result("b"),
    ]);
    mirror.apply(
        Event::Live(Live::Delta(Delta::Reasoning("hm".into()))),
        None,
        0,
        0,
    );
    let work = node(2, Part::Work(1));

    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "group: work",
            "  leaf: call 0 of 2",
            "  leaf: call 1 of 2",
            "  leaf: thinking",
        ]
    );
    assert_eq!(
        zoomed(&mirror, Zoom::Story),
        [
            "plain: prompt",
            "group closed: work",
            "  leaf: call 0 of 2",
            "  leaf: call 1 of 2",
            "  leaf: thinking",
        ]
    );
    assert_eq!(
        zoomed(&mirror, Zoom::All),
        [
            "plain: prompt",
            "group: work",
            "  leaf open: call 0 of 2",
            "  leaf open: call 1 of 2",
            "  leaf open: thinking",
        ]
    );

    // The reasoning becomes a thought of the work it was arriving under: the
    // row keeps its place and its depth, and only what it is said changes.
    let said: Record = serde_json::from_value(message(json!({
        "role": "assistant", "reasoning": "hm",
    })))
    .unwrap();
    mirror.apply(
        Event::Record {
            seq: 5,
            record: Arc::new(said),
        },
        None,
        0,
        0,
    );

    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "group: work",
            "  leaf: call 0 of 2",
            "  leaf: call 1 of 2",
            "  leaf: thought",
        ]
    );
    let planned = page::blocks(&mirror, Zoom::Steps);
    let keys: Vec<Key> = planned.iter().map(|block| block.key).collect();

    assert_eq!(keys.last(), Some(&node(5, Part::Thought)));
    assert!(!keys.contains(&Key::Thinking));
    // The work it joined is the same block as it was before.
    assert!(keys.contains(&work));
}

#[test]
fn the_arguments_of_a_call_that_is_no_record_yet_stand_for_themselves() {
    let mut mirror = mirror(vec![started(1), user("go")]);

    // The reasoning comes first, then the text, then the call it is writing:
    // the order its record will keep.
    for delta in [
        Delta::Reasoning("hm".into()),
        Delta::Text("so".into()),
        Delta::Call(None),
    ] {
        mirror.apply(Event::Live(Live::Delta(delta)), None, 0, 0);
    }

    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "leaf: thinking",
            "plain: saying",
            "plain: calling",
        ]
    );
}

/// The stamp of the block `key` at `now_ms`, with every arrived word shown.
fn stamp_at(mirror: &Mirror, key: Key, now_ms: u64) -> Option<u64> {
    let whole = page::Shown::whole(mirror);

    (page::blocks_at(mirror, Zoom::Steps, now_ms, &whole).iter())
        .find(|block| block.key == key)
        .map(|block| block.stamp)
}

#[test]
fn a_work_a_tool_still_owes_shines_until_the_result_is_here() {
    let mut mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a", "b"]),
        result("a"),
    ]);
    let call = node(2, Part::Call(1));

    // Nothing is owed while the owner reports no phase.
    assert_eq!(stamp_at(&mirror, call, 0), stamp_at(&mirror, call, 75));

    mirror.apply(
        Event::Status {
            status: Some(working()),
            runtime: Default::default(),
        },
        None,
        0,
        0,
    );

    assert_eq!(stamp_at(&mirror, call, 0), stamp_at(&mirror, call, 75));

    let allowed = serde_json::from_value(ruled("b", "allow", None)).unwrap();
    mirror.apply(
        Event::Record {
            seq: 4,
            record: Arc::new(allowed),
        },
        None,
        0,
        0,
    );

    // The authorized call and its list turn; the undecided call did not.
    let slack = stamp_at(&mirror, call, 0).unwrap();
    assert_ne!(Some(slack), stamp_at(&mirror, call, 75));
    let group = stamp_at(&mirror, node(2, Part::Work(1)), 0).unwrap();
    assert_ne!(Some(group), stamp_at(&mirror, node(2, Part::Work(1)), 75));

    // The result is here: nothing shines, whatever the clock says.
    let said: Record = serde_json::from_value(result("b")).unwrap();
    mirror.apply(
        Event::Record {
            seq: 5,
            record: Arc::new(said),
        },
        None,
        0,
        0,
    );

    assert_eq!(stamp_at(&mirror, call, 0), stamp_at(&mirror, call, 75));
    assert_eq!(
        stamp_at(&mirror, node(2, Part::Work(1)), 0),
        stamp_at(&mirror, node(2, Part::Work(1)), 75)
    );
}

#[test]
fn a_zoom_goes_around_its_three_views() {
    assert_eq!(Zoom::default(), Zoom::Story);

    let mut zoom = Zoom::default();
    let around: Vec<Zoom> = (0..3)
        .map(|_| {
            zoom = zoom.next();
            zoom
        })
        .collect();
    assert_eq!(around, [Zoom::Steps, Zoom::All, Zoom::Story]);
}

fn words(lines: Vec<Line>) -> Vec<String> {
    lines.into_iter().map(|line| line.text()).collect()
}

fn phase_status(phase: Phase) -> Event {
    Event::Status {
        status: Some(Status { phase, ..working() }),
        runtime: Default::default(),
    }
}

#[test]
fn every_folded_tool_call_is_one_row_and_agent_unfolds_full_prompt() {
    let long_prompt = format!("first line\nsecond line {}", "x".repeat(260));
    let cases = [
        (
            call("shell", json!({"command": "printf first\nprintf second"})),
            Some(tool_result(
                json!({"status": "exited", "exit_code": 0, "elapsed_ms": 200}),
            )),
        ),
        (
            call("shell", json!({"command": "\nprintf trimmed\npwd"})),
            Some(tool_result(json!({"status": "interrupted"}))),
        ),
        (
            call(
                "mcp",
                json!({"server": "docs", "tool": "find", "arguments": {"q": "a\nb"}}),
            ),
            Some(tool_result(
                json!({"status": "failed", "error": "boom\nsecond line", "elapsed_ms": 300}),
            )),
        ),
        (
            call(
                "agent",
                json!({"action": "send", "name": "review", "profile": "fast", "prompt": long_prompt, "attach": "notes.md"}),
            ),
            Some(tool_result(
                json!({"status": "exited", "exit_code": 1, "elapsed_ms": 200}),
            )),
        ),
        (
            call(
                "agent",
                json!({"action": "stop", "name": "review"}),
            ),
            Some(tool_result(
                json!({"status": "exited", "exit_code": 0, "elapsed_ms": 400}),
            )),
        ),
        (
            call("agent", json!({"action": "stop", "name": "review"})),
            Some(tool_result(
                json!({"status": "skipped", "reason": "denied"}),
            )),
        ),
        (
            message(json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "a",
                    "type": "function",
                    "function": {"name": "broken\ncall", "arguments": "{not json"}
                }]
            })),
            None,
        ),
    ];

    let env = Env::default();
    let key = node(1, Part::Call(0));

    for (called, outcome) in cases {
        let mut records = vec![started(1), called];
        if let Some(outcome) = outcome {
            records.push(outcome);
        }
        let mirror = mirror(records);
        let lines = Lines::new(&mirror, &env);

        for width in [0, 1, 2, 5, 12, 24, 40, 80] {
            let head = lines.head(&key, width, true);
            assert_eq!(head.len(), 1, "width {width} produced {} rows", head.len());
            assert!(
                columns(&head[0].text()) <= width,
                "width {width} overflowed: {:?}",
                head[0].text()
            );
        }
    }

    // Agent calls use the same single-row right-aligned facts (including elapsed_ms)
    // and unfold the full untruncated prompt.
    let agent_mirror = mirror(vec![
        started(1),
        call(
            "agent",
            json!({"action": "send", "name": "review", "prompt": long_prompt}),
        ),
        tool_result(json!({"status": "exited", "exit_code": 1, "elapsed_ms": 200})),
    ]);
    let agent_lines = Lines::new(&agent_mirror, &env);
    let head = words(agent_lines.head(&key, 48, true));
    assert_eq!(head.len(), 1);
    assert!(head[0].starts_with("review: first line second line "));
    assert!(head[0].ends_with("failed · 0.2s"));
    assert_eq!(columns(&head[0]), 48);

    let detail = agent_lines.detail(&key);
    assert!(detail.contains(&long_prompt));
    assert!(
        words(agent_lines.body(&key, 80))
            .join("")
            .contains(&"x".repeat(260))
    );

    // An agent stop uses the core's wording in the single-row head.
    let stop_mirror = mirror(vec![
        started(1),
        call("agent", json!({"action": "stop", "name": "review"})),
        tool_result(json!({"status": "exited", "exit_code": 0, "elapsed_ms": 200})),
    ]);
    let stop_head = words(Lines::new(&stop_mirror, &env).head(&key, 40, true));
    assert_eq!(stop_head.len(), 1);
    assert!(stop_head[0].starts_with("stop review"), "{stop_head:?}");
    assert!(stop_head[0].ends_with("0.2s"), "{stop_head:?}");

    // Narrow terminals clip facts onto the same row instead of spilling onto a second row.
    let narrow_mirror = mirror(vec![
        started(1),
        call("shell", json!({"command": "ls"})),
        tool_result(json!({"status": "interrupted"})),
    ]);
    let narrow_head = words(Lines::new(&narrow_mirror, &env).head(&key, 12, true));
    assert_eq!(narrow_head, ["ls interrupt"]);
}

#[test]
fn streaming_tool_names_render_repaint_and_obey_zoom() {
    let mut mirror = mirror(vec![started(1), user("go"), calls(&["a"]), result("a")]);
    mirror.apply(phase_status(Phase::Generating), None, 0, 0);
    mirror.apply(Event::Live(Live::Delta(Delta::Call(None))), None, 0, 0);

    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    assert_eq!(lines.statement(&Key::Calling), "call");
    assert_eq!(words(lines.head(&Key::Calling, 40, true)), ["call"]);

    let unnamed_stamp = stamp_at(&mirror, Key::Calling, 0).unwrap();

    mirror.apply(
        Event::Live(Live::Delta(Delta::Call(Some("shell".into())))),
        None,
        0,
        0,
    );
    let one_stamp = stamp_at(&mirror, Key::Calling, 0).unwrap();
    assert_ne!(one_stamp, unnamed_stamp);

    let lines = Lines::new(&mirror, &env);
    assert_eq!(lines.statement(&Key::Calling), "call · shell");
    assert_eq!(words(lines.head(&Key::Calling, 40, true)), ["call · shell"]);

    mirror.apply(
        Event::Live(Live::Delta(Delta::Call(Some("mcp".into())))),
        None,
        0,
        0,
    );
    let two_stamp = stamp_at(&mirror, Key::Calling, 0).unwrap();
    assert_ne!(two_stamp, one_stamp);

    let lines = Lines::new(&mirror, &env);
    assert_eq!(lines.statement(&Key::Calling), "call · shell, mcp");
    assert_eq!(
        words(lines.head(&Key::Calling, 40, true)),
        ["call · shell, mcp"]
    );

    // Zoom::Story folds Key::Calling into the closed Work group; Steps/All keep it open.
    assert_eq!(
        zoomed(&mirror, Zoom::Story),
        [
            "plain: prompt",
            "group closed: work",
            "  leaf: call 0 of 2",
            "  plain: calling",
        ]
    );
    assert_eq!(
        zoomed(&mirror, Zoom::Steps),
        [
            "plain: prompt",
            "group: work",
            "  leaf: call 0 of 2",
            "  plain: calling",
        ]
    );
    assert_eq!(
        zoomed(&mirror, Zoom::All),
        [
            "plain: prompt",
            "group: work",
            "  leaf open: call 0 of 2",
            "  plain: calling",
        ]
    );
}

#[test]
fn non_active_phases_stop_history_shine() {
    let mut mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a"]),
        ruled("a", "allow", None),
    ]);
    let call_key = node(2, Part::Call(0));
    let env = Env::default();

    mirror.apply(phase_status(Phase::Tool), None, 0, 0);
    assert!(Lines::new(&mirror, &env).active(&call_key));
    assert_ne!(
        stamp_at(&mirror, call_key, 0),
        stamp_at(&mirror, call_key, 75)
    );

    for phase in [
        Phase::Retrying,
        Phase::Offline,
        Phase::Queued,
        Phase::Approval,
    ] {
        mirror.apply(phase_status(phase), None, 0, 0);
        assert!(
            !Lines::new(&mirror, &env).active(&call_key),
            "phase {phase:?} should not shine history"
        );
        assert_eq!(
            stamp_at(&mirror, call_key, 0),
            stamp_at(&mirror, call_key, 75)
        );
    }
}

#[test]
fn arriving_steps_fold_counts_and_shine_after_work_and_edit() {
    let env = Env::default();

    // After a recorded Work call, arriving calls fold into Work's count and shine.
    let mut after_work = mirror(vec![
        started(1),
        user("go"),
        calls(&["a"]),
        tool_result(json!({"status": "exited", "exit_code": 0})),
    ]);
    after_work.apply(phase_status(Phase::Generating), None, 0, 0);
    after_work.apply(
        Event::Live(Live::Delta(Delta::Call(Some("shell".into())))),
        None,
        0,
        0,
    );
    after_work.apply(
        Event::Live(Live::Delta(Delta::Call(Some("mcp".into())))),
        None,
        0,
        0,
    );

    let work = node(2, Part::Work(1));
    let lines = Lines::new(&after_work, &env);
    assert_eq!(words(lines.head(&work, 40, true)), ["3 calls"]);

    // After an Edit (compaction), it is a regular child of the action list:
    // Zoom::Story keeps one Work group with the edit and the arriving call,
    // never a nested list of its own. The group shines and counts both.
    let compaction = json!({
        "type": "edit",
        "kind": "compaction",
        "entries": [{"role": "assistant", "prompt": "checkpoint", "content": "summary"}]
    });
    let mut after_edit = mirror(vec![started(1), user("go"), compaction]);
    after_edit.apply(phase_status(Phase::Generating), None, 0, 0);
    after_edit.apply(
        Event::Live(Live::Delta(Delta::Call(Some("shell".into())))),
        None,
        0,
        0,
    );

    assert_eq!(
        zoomed(&after_edit, Zoom::Story),
        [
            "plain: prompt",
            "group closed: work",
            "  leaf: edit",
            "  plain: calling",
        ]
    );
    assert!(
        !page::blocks(&after_edit, Zoom::Story)
            .iter()
            .any(|block| matches!(block.key, Key::Between(_))),
        "a compaction never makes a nested action list"
    );
    let edit_id = lh_session::history::Id {
        seq: 2,
        part: Part::Edit,
    };
    let work = node(2, Part::Work(0));
    let lines = Lines::new(&after_edit, &env);
    assert!(!lines.active(&Key::Node(edit_id)));
    assert!(lines.active(&work));
    assert_eq!(
        words(lines.head(&work, 40, true)),
        ["1 call · 1 compaction"]
    );

    let story_stamp = |now_ms| {
        let whole = page::Shown::whole(&after_edit);

        page::blocks_at(&after_edit, Zoom::Story, now_ms, &whole)
            .into_iter()
            .find(|block| block.key == work)
            .map(|block| block.stamp)
    };
    assert_ne!(story_stamp(0), story_stamp(125));
}

#[test]
fn live_thinking_switches_label_to_thought_when_thinking_stops() {
    let mut mirror = mirror(vec![started(1), user("go")]);
    mirror.apply(
        Event::Live(Live::Delta(Delta::Reasoning("hm".into()))),
        None,
        0,
        0,
    );
    let env = Env::default();

    // Without active Thinking phase, label is "thought" and nothing shines.
    let lines = Lines::new(&mirror, &env);
    assert_eq!(lines.statement(&Key::Thinking), "thought · hm");
    assert_eq!(
        words(lines.head(&Key::Thinking, 40, true)),
        ["thought · hm"]
    );

    // During Phase::Thinking, label is "thinking" and its row shines.
    mirror.apply(phase_status(Phase::Thinking), None, 0, 0);
    let active_stamp = stamp_at(&mirror, Key::Thinking, 0).unwrap();
    let lines = Lines::new(&mirror, &env);
    assert_eq!(lines.statement(&Key::Thinking), "thinking · hm");
    assert_eq!(
        words(lines.head(&Key::Thinking, 40, true)),
        ["thinking · hm"]
    );

    // Once phase moves to Generating, label flips back to "thought" and stamp updates.
    mirror.apply(phase_status(Phase::Generating), None, 0, 0);
    let settled_stamp = stamp_at(&mirror, Key::Thinking, 0).unwrap();
    assert_ne!(settled_stamp, active_stamp);
    let lines = Lines::new(&mirror, &env);
    assert_eq!(lines.statement(&Key::Thinking), "thought · hm");
    assert_eq!(
        words(lines.head(&Key::Thinking, 40, true)),
        ["thought · hm"]
    );
}

#[test]
fn wrapped_markdown_lists_use_hanging_indent() {
    let mirror = mirror(vec![
        started(1),
        answer("- alpha beta gamma\n10. one two three\n  - nested wrap item"),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let rendered = words(lines.head(&node(1, Part::Text), 14, true));

    assert_eq!(
        rendered,
        [
            "- alpha beta",
            "  gamma",
            "10. one two",
            "    three",
            "  - nested",
            "    wrap item",
        ]
    );
}

#[test]
fn streaming_calling_row_stays_single_line_at_narrow_width_and_collapses_newlines() {
    let mut mirror = mirror(vec![started(1), user("go")]);
    mirror.apply(
        Event::Live(Live::Delta(Delta::Call(Some("first\ntool".into())))),
        None,
        0,
        0,
    );
    mirror.apply(
        Event::Live(Live::Delta(Delta::Call(Some(
            "second_very_long_tool_name".into(),
        )))),
        None,
        0,
        0,
    );
    mirror.apply(phase_status(Phase::Generating), None, 0, 0);

    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let narrow = lines.head(&Key::Calling, 12, true);
    assert_eq!(narrow.len(), 1, "{narrow:?}");
    assert!(
        !narrow[0].text().contains('\n'),
        "calling head should not contain newlines: {:?}",
        narrow[0].text()
    );

    let wide = words(lines.head(&Key::Calling, 80, true));
    assert_eq!(wide.len(), 1);
    assert!(
        wide[0].starts_with("call · first tool, second_very_long_tool_name"),
        "{wide:?}"
    );
}

#[test]
fn what_arrives_after_a_rewind_stands_in_the_turn_that_opens_there() {
    let mut mirror = mirror(vec![
        started(1),
        user("old prompt"),
        answer("old answer"),
        done(1),
        json!({ "type": "rewind", "to": 0 }),
    ]);
    for delta in [
        Delta::Reasoning("thinking".into()),
        Delta::Call(Some("shell".into())),
    ] {
        mirror.apply(Event::Live(Live::Delta(delta)), None, 0, 0);
    }
    mirror.apply(phase_status(Phase::Thinking), None, 0, 0);

    // The turn the rewind took is no turn of the page: nothing arriving
    // belongs to it, and no block of it is drawn.
    let blocks = lh_view::page::blocks(&mirror, Zoom::All);
    assert!(blocks.is_empty(), "{blocks:?}");

    // Once a turn opens where the conversation went, what arrives stands in
    // it, at the left edge and never under a branch of the old one.
    let mut active = crate::common::mirror(vec![
        started(1),
        user("old prompt"),
        answer("old answer"),
        done(1),
        json!({ "type": "rewind", "to": 0 }),
        started(2),
    ]);
    for delta in [
        Delta::Reasoning("thinking".into()),
        Delta::Call(Some("shell".into())),
    ] {
        active.apply(Event::Live(Live::Delta(delta)), None, 0, 0);
    }
    active.apply(phase_status(Phase::Thinking), None, 0, 0);

    let active_blocks = lh_view::page::blocks(&active, Zoom::All);
    assert!(
        active_blocks
            .iter()
            .any(|block| block.depth == 0 && block.key == Key::Thinking),
        "expected depth-0 arriving block after rewind: {active_blocks:?}"
    );
    assert!(
        active_blocks
            .iter()
            .all(|block| !matches!(block.key, Key::Node(_))),
        "the turn the rewind left is drawn: {active_blocks:?}"
    );
}

#[test]
fn folded_tool_call_with_long_command_and_long_error_preserves_error_on_single_row() {
    use lh_front::width::columns;
    use lh_view::{outline::Content, page::lines::Lines};
    use serde_json::json;

    let long_cmd = format!("cargo test {}", "very_long_module_name_".repeat(5));
    let long_err = format!("failed: {}", "permission denied on path ".repeat(4));
    let mirror = mirror(vec![
        started(1),
        call("shell", json!({ "command": long_cmd })),
        json!({
            "type": "message",
            "message": {
                "role": "tool",
                "tool_call_id": "a",
                "content": "",
                "result": {"status": "failed", "error": long_err},
            }
        }),
        done(1),
    ]);
    let env = Env::default();
    let lines = Lines::new(&mirror, &env);
    let key = node(1, Part::Call(0));

    for width in [80usize, 40, 12, 6, 4, 1] {
        let head = lines.head(&key, width, true);
        assert_eq!(head.len(), 1, "width {width}: folded call took >1 row");
        let text = head[0].text();
        assert!(
            columns(&text) <= width,
            "width {width}: exceeded width ({text:?})"
        );
        if width >= 20 {
            assert!(
                text.contains("failed"),
                "width {width}: long error was completely dropped: {text:?}"
            );
        } else if width >= 12 {
            assert!(
                text.contains("fail"),
                "width {width}: long error prefix was completely dropped: {text:?}"
            );
        }
    }
}
