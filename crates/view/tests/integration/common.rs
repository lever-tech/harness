//! Records written by hand, shared by the page and its line snapshots.
use lh_core::status::{Phase, Status};
use lh_core::time::Wall;
use lh_session::{
    client::Mirror,
    protocol::{Event, Glance},
    record::Record,
};
use serde_json::{Value, json};
use std::sync::Arc;

/// Wrap a message in its durable record.
pub fn message(message: Value) -> Value {
    json!({"type": "message", "message": message})
}

/// Record a user prompt: somebody's input, as a view need not know whose.
pub fn user(text: &str) -> Value {
    json!({"type": "message", "input": 1, "message": {"role": "user", "content": text}})
}

/// Record what lh told the model in a prompt's place.
pub fn note(text: &str) -> Value {
    message(json!({"role": "user", "content": text, "prompt": "note"}))
}

/// Record a shell batch with the named calls.
pub fn calls(ids: &[&str]) -> Value {
    let call = |id: &&str| json!({"id": id, "type": "function", "function": {"name": "shell", "arguments": "{}"}});
    let calls: Vec<Value> = ids.iter().map(call).collect();

    message(json!({"role": "assistant", "tool_calls": calls}))
}

/// Record a clean result for one call.
pub fn result(call: &str) -> Value {
    message(json!({
        "role": "tool", "tool_call_id": call, "content": "ok", "result": {"status": "exited", "exit_code": 0},
    }))
}

/// Record what policy decided about one call, and the person's answer when
/// they gave one: `allow`, `ask`, or `deny`, and `allow_once` for an ask.
pub fn ruled(call: &str, decision: &str, approval: Option<&str>) -> Value {
    json!({
        "type": "policy", "tool_call_id": call, "decision": decision, "approval": approval,
    })
}

/// Record an assistant answer.
pub fn answer(text: &str) -> Value {
    message(json!({"role": "assistant", "content": text}))
}

/// Begin a numbered turn.
pub fn started(turn: u64) -> Value {
    json!({"type": "started", "turn": turn, "at_ms": 1})
}

/// Complete a numbered turn.
pub fn done(turn: u64) -> Value {
    let timing = json!({"total_ms": 0, "ended_unix_ms": 0, "by_phase": {}});
    json!({"type": "done", "turn": turn, "outcome": "completed", "timing": timing})
}

/// Record a queued prompt.
pub fn queued(id: u64) -> Value {
    json!({
        "type": "input", "id": id, "client": "00000000000000aa", "key": id,
        "text": "wait", "at_ms": 1,
    })
}

/// What the owner reports while a tool runs: a phase, and no call named.
pub fn working() -> Status {
    Status {
        run: 1,
        phase: Phase::Tool,
        phase_elapsed_ms: 0,
        turn_started_unix_ms: Wall::from_millis(0),
        turn_elapsed_ms: 0,
        attempt: 1,
        retry: None,
        call: None,
    }
}

/// Fold handwritten records into a subscribed mirror.
pub fn mirror(records: Vec<Value>) -> Mirror {
    let mut mirror = Mirror::new("s").paged(64);

    mirror.apply(
        Event::Head {
            next: 0,
            glance: Box::new(Glance::default()),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
        None,
        0,
        0,
    );
    for (seq, record) in records.into_iter().enumerate() {
        let record: Record = serde_json::from_value(record).unwrap();
        mirror.apply(
            Event::Record {
                seq: seq as u64,
                record: Arc::new(record),
            },
            None,
            0,
            0,
        );
    }

    mirror
}

/// Name a node at its handwritten record address.
pub fn node(seq: u64, part: lh_session::history::Part) -> lh_view::page::Key {
    lh_view::page::Key::Node(lh_session::history::Id { seq, part })
}

/// Supply the otherwise irrelevant attempt fields for handwritten metering or errors.
pub fn attempt(fields: Value) -> Value {
    let mut value = serde_json::to_value(lh_core::record::Attempt::default()).unwrap();
    value
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    value
        .as_object_mut()
        .unwrap()
        .insert("type".into(), json!("attempt"));
    value
}

/// Record a call with explicit tool arguments.
pub fn call(name: &str, args: Value) -> Value {
    message(json!({
        "role": "assistant", "tool_calls": [{
            "id": "a", "type": "function",
            "function": {"name": name, "arguments": args.to_string()},
        }],
    }))
}

/// A tool's model-visible text and structured termination facts.
pub fn tool_result(facts: Value) -> Value {
    message(
        json!({"role": "tool", "tool_call_id": "a", "content": "model saw this", "result": facts}),
    )
}

use lh_front::keys::{Code, Key};
use lh_front::width::clusters;
use lh_view::composer::Composer;

/// Place a caret at a fixture's cluster seam, not at a byte or scalar offset.
pub fn at(marked: &str) -> Composer {
    let seam = marked.find('|').unwrap();
    let text = marked.replacen('|', "", 1);
    let remaining = clusters(&text[seam..]).count();
    let mut editor = Composer::new();
    editor.set(text).unwrap();
    for _ in 0..remaining {
        editor.key(Key::new(Code::Left));
    }
    editor
}

/// Press one unbound key using the same key vocabulary as the view's keymap.
pub fn press(editor: &mut Composer, binding: &str) -> bool {
    let key = Key::read(binding).unwrap().for_binding();
    editor.key(key)
}

/// Deliver printable input one decoded character at a time.
pub fn typing(editor: &mut Composer, text: &str) {
    for ch in text.chars() {
        assert!(editor.key(Key::new(Code::Char(ch))));
    }
}

/// Compare source text and a laid-out caret against another cluster-seam fixture.
pub fn assert_at(editor: &mut Composer, marked: &str) {
    let mut expected = at(marked);
    assert_eq!(editor.text(), expected.text());
    assert_eq!(editor.lay(80, 100).cursor, expected.lay(80, 100).cursor);
}
