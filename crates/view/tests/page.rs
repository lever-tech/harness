//! Which blocks a session is, from a log written by hand.
use lh_session::{
    history::Part,
    machine::{Delta, Live},
    protocol::{Event, Glance, Mirror},
    record::Record,
};
use lh_view::{
    outline::Shape,
    page::{self, Key},
};
use serde_json::{Value, json};
use std::sync::Arc;

fn message(message: Value) -> Value {
    json!({"type": "message", "message": message})
}

fn user(text: &str) -> Value {
    message(json!({"role": "user", "content": text}))
}

fn calls(ids: &[&str]) -> Value {
    let call = |id: &&str| json!({"id": id, "type": "function", "function": {"name": "shell", "arguments": "{}"}});
    let calls: Vec<Value> = ids.iter().map(call).collect();

    message(json!({"role": "assistant", "tool_calls": calls}))
}

fn result(call: &str) -> Value {
    message(json!({
        "role": "tool", "tool_call_id": call, "content": "ok", "result": {"status": "exited"},
    }))
}

fn answer(text: &str) -> Value {
    message(json!({"role": "assistant", "content": text}))
}

fn started(turn: u64) -> Value {
    json!({"type": "started", "turn": turn, "at_ms": 1})
}

fn done(turn: u64) -> Value {
    let timing = json!({"total_ms": 0, "ended_unix_ms": 0, "by_phase": {}});
    json!({"type": "done", "turn": turn, "outcome": "completed", "timing": timing})
}

fn queued(id: u64) -> Value {
    json!({
        "type": "input", "id": id, "client": "00000000000000aa", "key": id,
        "text": "wait", "at_ms": 1,
    })
}

fn mirror(records: Vec<Value>) -> Mirror {
    let mut mirror = Mirror::new(64);

    mirror.apply(Event::Head {
        next: 0,
        glance: Box::new(Glance::default()),
        status: None,
    });
    for (seq, record) in records.into_iter().enumerate() {
        let record: Record = serde_json::from_value(record).unwrap();
        mirror.apply(Event::Record {
            seq: seq as u64,
            record: Arc::new(record),
        });
    }

    mirror
}

/// One line per block: its depth, its shape, what it is.
fn outline(mirror: &Mirror) -> Vec<String> {
    (page::blocks(mirror).iter())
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
                Key::Saying => "saying".into(),
                Key::Queued(id) => format!("queued {id}"),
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
    let stamp = |mirror: &Mirror| page::blocks(mirror)[3].stamp;
    let before = stamp(&mirror);

    let result: Record = serde_json::from_value(result("d")).unwrap();
    mirror.apply(Event::Record {
        seq: 9,
        record: Arc::new(result),
    });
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
        mirror.apply(Event::Live(Live::Delta(delta)));
    }

    assert_eq!(
        outline(&mirror),
        [
            "plain: prompt",
            "leaf open: thinking",
            "plain: saying",
            "plain: queued 1",
            "plain: queued 2",
        ]
    );
}
