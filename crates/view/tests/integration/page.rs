//! Which blocks a session is, from a log written by hand.
use super::common::*;
use lh_session::{
    client::Mirror,
    history::Part,
    machine::{Delta, Live},
    protocol::Event,
    record::Record,
};
use lh_view::{
    outline::Shape,
    page::{self, Key, Zoom},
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
                    Part::Rewind => "rewind".into(),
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
fn a_lone_call_stands_for_itself_and_several_are_a_list() {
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
            "leaf: call 0 of 2",
            "plain: text",
            "group: work",
            "  leaf: call 0 of 5",
            "  leaf: call 1 of 5",
            "  leaf: call 0 of 8",
        ]
    );

    // A block's stamp moves when its lines would: here, the call's result.
    let stamp = |mirror: &Mirror| page::blocks(mirror, Zoom::Steps)[3].stamp;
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
fn a_turn_ends_in_a_footer_and_a_rewind_closes_over_what_it_left() {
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

    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "plain: text",
            "leaf: footer",
            "group closed: rewind",
            "  plain: prompt",
            "  plain: text",
            "  leaf: footer",
        ]
    );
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
            "leaf: call 0 of 7",
            "plain: text",
            "leaf: footer",
            // A turn that still runs has said what it said: each message of
            // its is a message here too.
            "plain: prompt",
            "leaf: call 0 of 13",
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
            "leaf: call 0 of 3",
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
            "leaf: call 0 of 3",
            "plain: text",
            "group: work",
            "  leaf: call 0 of 6",
            "  leaf: call 1 of 6",
            "leaf: footer",
        ]
    );
}

#[test]
fn in_the_story_one_thing_done_stands_for_itself() {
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
            "leaf: call 0 of 2",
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
        json!({"type": "rewind", "to": 1}),
    ]);

    assert_eq!(
        zoomed(&mirror, Zoom::All),
        [
            "plain: prompt",
            "group: rewind",
            "  group: work",
            "    leaf open: call 0 of 2",
            "    leaf open: call 1 of 2",
            "  plain: text",
            "  leaf open: footer",
        ]
    );
    assert_eq!(
        zoomed(&mirror, Zoom::Steps),
        [
            "plain: prompt",
            "group closed: rewind",
            "  group: work",
            "    leaf: call 0 of 2",
            "    leaf: call 1 of 2",
            "  plain: text",
            "  leaf: footer",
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
        Delta::Call,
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

/// The stamp of the block `key` at `now_ms`.
fn stamp_at(mirror: &Mirror, key: Key, now_ms: u64) -> Option<u64> {
    (page::blocks_at(mirror, Zoom::Steps, now_ms).iter())
        .find(|block| block.key == key)
        .map(|block| block.stamp)
}

#[test]
fn a_work_a_tool_still_owes_turns_its_mark_until_the_result_is_here() {
    let mut mirror = mirror(vec![
        started(1),
        user("go"),
        calls(&["a", "b"]),
        result("a"),
    ]);
    let call = node(2, Part::Call(1));

    // Nothing is owed while the owner reports no phase.
    assert_eq!(stamp_at(&mirror, call, 0), stamp_at(&mirror, call, 125));

    mirror.apply(
        Event::Status {
            status: Some(working()),
            runtime: Default::default(),
        },
        None,
        0,
        0,
    );

    assert_eq!(stamp_at(&mirror, call, 0), stamp_at(&mirror, call, 125));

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
    assert_ne!(Some(slack), stamp_at(&mirror, call, 125));
    let group = stamp_at(&mirror, node(2, Part::Work(1)), 0).unwrap();
    assert_ne!(Some(group), stamp_at(&mirror, node(2, Part::Work(1)), 125));

    // The result is here: nothing turns, whatever the clock says.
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

    assert_eq!(stamp_at(&mirror, call, 0), stamp_at(&mirror, call, 125));
    assert_eq!(
        stamp_at(&mirror, node(2, Part::Work(1)), 0),
        stamp_at(&mirror, node(2, Part::Work(1)), 125)
    );
}

#[test]
fn a_zoom_steps_to_its_ends_and_goes_around() {
    assert_eq!(Zoom::default(), Zoom::Steps);
    assert_eq!(Zoom::Steps.step(false), Zoom::Story);
    assert_eq!(Zoom::Story.step(false), Zoom::Story);
    assert_eq!(Zoom::Steps.step(true), Zoom::All);
    assert_eq!(Zoom::All.step(true), Zoom::All);

    let mut zoom = Zoom::Steps;
    let around: Vec<Zoom> = (0..3)
        .map(|_| {
            zoom = zoom.next();
            zoom
        })
        .collect();
    assert_eq!(around, [Zoom::All, Zoom::Story, Zoom::Steps]);
}
