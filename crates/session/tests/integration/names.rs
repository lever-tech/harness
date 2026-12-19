//! What a name means at every point of the log: ordinals, bindings and
//! attachments, through results, edits and rewinds.
use lh_core::time::Wall;
use lh_core::{
    conversation::{Message, User},
    media::{Kind as MediaKind, Media},
    value::Ref,
};
use lh_session::{
    fold::{Meaning, State},
    record::{Record, VERSION},
};
use serde_json::{Value, json};

fn record(value: Value) -> Record {
    serde_json::from_value(value).unwrap()
}

fn take(state: &mut State, values: Value) {
    for value in values.as_array().unwrap() {
        if let Some(values) = value.as_array() {
            take(state, json!(values));
        } else {
            state.apply(&record(value.clone())).unwrap();
        }
    }
}

/// A reference whose digest is `byte` repeated: enough to tell values apart.
fn value(byte: u8) -> Value {
    json!({"id": format!("{byte:02x}").repeat(32), "kind": "bytes", "bytes": byte})
}

fn held(byte: u8) -> Meaning {
    Meaning::Value(serde_json::from_value::<Ref>(value(byte)).unwrap())
}

fn started(turn: u64) -> Value {
    json!({"type": "started", "turn": turn, "at_ms": turn})
}

fn done(turn: u64) -> Value {
    json!({"type": "done", "turn": turn, "outcome": "completed",
           "timing": {"total_ms": 0, "ended_unix_ms": 9, "by_phase": {}}})
}

fn user(text: &str) -> Value {
    json!({"type": "message", "message": {"role": "user", "content": text}})
}

/// A reply whose calls are shell commands named like their IDs.
fn reply(calls: &[(&str, Option<&str>)]) -> Value {
    let calls: Vec<Value> = (calls.iter())
        .map(|(id, store)| {
            let mut arguments = json!({"command": id});
            if let Some(store) = store {
                arguments["store"] = json!(store);
            }

            json!({"id": id, "type": "function",
                   "function": {"name": "shell", "arguments": arguments.to_string()}})
        })
        .collect();

    json!({"type": "message",
           "message": {"role": "assistant", "content": "", "tool_calls": calls}})
}

fn allowed(call: &str, outcome: Value) -> Value {
    json!([allow(call), result(call, outcome)])
}

fn allow(call: &str) -> Value {
    json!({"type": "policy", "tool_call_id": call, "decision": "allow", "approval": null})
}

fn result(call: &str, result: Value) -> Value {
    json!({"type": "message",
           "message": {"role": "tool", "tool_call_id": call, "content": "shown", "result": result}})
}

/// Records 0..=11: one turn whose reply makes three calls.
fn one_turn() -> State {
    let mut state = State::default();

    take(
        &mut state,
        json!([
            {"type": "session", "version": VERSION, "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
             "directory": "/", "created_ms": 1},
            {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
             "model": "m", "max_tokens": null, "instructions": "be brief",
             "tools": [], "extra_body": null, "cache_ttl": null},
            started(1),
            user("go"),
            reply(&[("a", Some("x")), ("b", Some("y")), ("c", None)]),
            allowed("a", json!({"status": "exited", "exit_code": 0, "value": value(1), "bound": "x",
                               "parts": [{"name": "stderr", "value": value(2)}]})),
            allowed("b", json!({"status": "failed", "error": "SpawnFailed"})),
            allowed("c", json!({"status": "exited", "exit_code": 1, "value": value(3)})),
            done(1),
        ]),
    );

    state
}

#[test]
fn a_number_is_a_calls_value_and_a_stored_name_is_what_a_result_bound() {
    let state = one_turn();

    assert_eq!(state.ordinal("a"), Some(0));
    assert_eq!(state.ordinal("c"), Some(2));
    assert_eq!(state.ordinal("z"), None);

    assert_eq!(state.meaning("0"), Some(held(1)));
    assert_eq!(state.meaning("0/stderr"), Some(held(2)));
    assert_eq!(state.meaning("2"), Some(held(3)));
    assert_eq!(state.meaning("x"), Some(held(1)));

    // A call that produced nothing means nothing, and binds nothing.
    assert_eq!(state.meaning("1"), None);
    assert_eq!(state.meaning("y"), None);

    // Nor does a number written another way, a part a result lacks, or a
    // call that was never made.
    assert_eq!(state.meaning("00"), None);
    assert_eq!(state.meaning("0/stdout"), None);
    assert_eq!(state.meaning("1/stderr"), None);
    assert_eq!(state.meaning("3"), None);
    assert_eq!(state.meaning("never"), None);

    // A mount is recognised by its spelling; the host says what it holds.
    assert_eq!(state.meaning("docs/a.md"), Some(Meaning::Mounted));
}

#[test]
fn a_binding_outlives_the_context_and_a_rewind_restores_its_destinations() {
    let mut state = one_turn();

    // Records 12..=17: a second turn stores `x` again.
    take(
        &mut state,
        json!([
            started(2),
            user("again"),
            reply(&[("d", Some("x"))]),
            allowed(
                "d",
                json!({"status": "exited", "exit_code": 0, "value": value(4), "bound": "x"})
            ),
            done(2),
        ]),
    );
    assert_eq!(state.meaning("x"), Some(held(4)));
    assert_eq!(state.bindings_at(4).len(), 0);
    assert_eq!(
        state.bindings_at(11)["x"],
        serde_json::from_value(value(1)).unwrap()
    );
    assert_eq!(
        state.bindings_at(16)["x"],
        serde_json::from_value(value(4)).unwrap()
    );

    // Record 18: a compaction drops every call from the context. The names
    // mean what they meant.
    take(
        &mut state,
        json!([{"type": "edit", "kind": "compaction",
                "entries": [{"role": "user", "content": "summary"}]}]),
    );
    assert_eq!(state.ordinal("a"), None);
    assert_eq!(state.meaning("x"), Some(held(4)));
    assert_eq!(state.meaning("0"), Some(held(1)));
    assert_eq!(state.meaning("0/stderr"), Some(held(2)));

    // Record 19: back to the end of the first turn. `x` is the first turn's;
    // the abandoned call keeps its number and its value.
    take(&mut state, json!([{"type": "rewind", "to": 11}]));
    assert_eq!(state.meaning("x"), Some(held(1)));
    assert_eq!(state.meaning("3"), Some(held(4)));
    assert_eq!(state.ordinal("a"), Some(0));

    // Records 20..=25: a new line of work. Its call takes the next ordinal,
    // never the abandoned one's.
    take(
        &mut state,
        json!([
            started(3),
            user("another way"),
            reply(&[("e", Some("x"))]),
            allowed(
                "e",
                json!({"status": "exited", "exit_code": 0, "value": value(5), "bound": "x"})
            ),
            done(3),
        ]),
    );
    assert_eq!(state.ordinal("e"), Some(4));
    assert_eq!(state.meaning("x"), Some(held(5)));

    // Record 26: forward to the abandoned line, then record 27: back again.
    take(&mut state, json!([{"type": "rewind", "to": 17}]));
    assert_eq!(state.meaning("x"), Some(held(4)));

    take(&mut state, json!([{"type": "rewind", "to": 25}]));
    assert_eq!(state.meaning("x"), Some(held(5)));

    // The history answers for any record, across every rewind.
    let at = |seq| state.bindings_at(seq).get("x").cloned().map(Meaning::Value);
    assert_eq!(at(3), None);
    assert_eq!(at(6), Some(held(1)));
    assert_eq!(at(17), Some(held(4)));
    assert_eq!(at(19), Some(held(1)));
    assert_eq!(at(22), Some(held(1)));
    assert_eq!(at(24), Some(held(5)));
    assert_eq!(at(26), Some(held(4)));
    assert_eq!(at(27), Some(held(5)));
}

#[test]
fn a_replayed_log_means_what_the_live_one_did() {
    let mut live = State::default();
    let mut log = Vec::new();

    let lines = json!([
        {"type": "session", "version": VERSION, "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
         "directory": "/", "created_ms": 1},
        {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
         "model": "m", "max_tokens": null, "instructions": "be brief",
         "tools": [], "extra_body": null, "cache_ttl": null},
        started(1),
        user("go"),
        reply(&[("a", Some("x"))]),
        allowed("a", json!({"status": "exited", "exit_code": 0, "value": value(1), "bound": "x"})),
        done(1),
        started(2),
        user("again"),
        reply(&[("b", Some("x"))]),
        allowed("b", json!({"status": "exited", "exit_code": 0, "value": value(2), "bound": "x"})),
        done(2),
        {"type": "rewind", "to": 7},
    ]);

    for line in lines.as_array().unwrap() {
        let values = line
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![line.clone()]);
        for value in values {
            let record = record(value);
            live.apply(&record).unwrap();
            log.push(record);
        }
    }

    let replayed = State::replay(&log).unwrap();

    for name in ["0", "1", "x"] {
        assert_eq!(replayed.meaning(name), live.meaning(name));
    }
    assert_eq!(replayed.meaning("x"), Some(held(1)));
    assert_eq!(replayed.bindings_at(13), live.bindings_at(13));
}

#[test]
fn a_result_that_names_values_wrongly_is_refused_and_changes_nothing() {
    let mut state = State::default();

    take(
        &mut state,
        json!([
            {"type": "session", "version": VERSION, "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
             "directory": "/", "created_ms": 1},
            {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
             "model": "m", "max_tokens": null, "instructions": "be brief",
             "tools": [], "extra_body": null, "cache_ttl": null},
            started(1),
            user("go"),
            reply(&[("a", Some("x"))]),
            allow("a"),
        ]),
    );

    let refused = |state: &mut State, wrong: Value| {
        assert!(state.apply(&record(result("a", wrong))).is_err());
        assert_eq!(state.meaning("0"), None);
        assert_eq!(state.meaning("x"), None);
    };

    // A name without a value to bind.
    refused(
        &mut state,
        json!({"status": "failed", "error": "SpawnFailed", "bound": "x"}),
    );

    // A name `store` could not have given.
    refused(
        &mut state,
        json!({"status": "exited", "exit_code": 0, "value": value(1), "bound": "7"}),
    );

    // A value larger than a value may be.
    let mut large = value(1);
    large["bytes"] = json!(16 * 1024 * 1024 + 1);
    refused(
        &mut state,
        json!({"status": "exited", "exit_code": 0, "value": large}),
    );

    // The same part twice.
    let part = json!({"name": "stderr", "value": value(2)});
    refused(
        &mut state,
        json!({"status": "exited", "exit_code": 0, "value": value(1), "parts": [part, part]}),
    );

    let right = json!({"status": "exited", "exit_code": 0, "value": value(1), "bound": "x"});
    state.apply(&record(result("a", right))).unwrap();
    assert_eq!(state.meaning("x"), Some(held(1)));
}

#[test]
fn an_attachment_is_named_by_the_context_and_a_stored_name_comes_first() {
    let mut state = one_turn();

    let mut message = User {
        content: "look".into(),
        ..User::default()
    };
    message.files.push(
        Media::new(
            MediaKind::Png,
            9,
            Some((1, 1)),
            lh_core::value::Id::try_from("ab".repeat(32)).unwrap(),
        )
        .unwrap()
        .named("x".into())
        .unwrap(),
    );
    let shot = Media::new(
        MediaKind::Png,
        9,
        Some((1, 1)),
        lh_core::value::Id::try_from("cd".repeat(32)).unwrap(),
    );
    message
        .files
        .push(shot.unwrap().named("shot.png".into()).unwrap());

    let expected = message.files[1].value_ref().unwrap();
    state.apply(&record(started(2))).unwrap();
    state
        .apply(&Record::Message {
            message: Box::new(message.into()),
            input: None,
            completions: Vec::new(),
        })
        .unwrap();

    assert_eq!(state.meaning("shot.png"), Some(Meaning::Value(expected)));
    assert_eq!(state.meaning("x"), Some(held(1)));
}

#[test]
fn oversized_attachments_are_omitted_from_listing() {
    let mut state = one_turn();
    let mut message = User {
        content: "look".into(),
        ..User::default()
    };
    message.files.push(
        Media::new(
            lh_core::media::Kind::Png,
            4096,
            Some((10, 10)),
            lh_core::value::Id::try_from("ab".repeat(32)).unwrap(),
        )
        .unwrap()
        .named("small.png".into())
        .unwrap(),
    );
    message.files.push(
        Media::new(
            lh_core::media::Kind::Png,
            lh_core::value::VALUE_LIMIT as usize + 1,
            Some((1000, 1000)),
            lh_core::value::Id::try_from("cd".repeat(32)).unwrap(),
        )
        .unwrap()
        .named("huge.png".into())
        .unwrap(),
    );

    state.apply(&record(started(2))).unwrap();
    state
        .apply(&Record::Message {
            message: Box::new(message.into()),
            input: None,
            completions: Vec::new(),
        })
        .unwrap();

    let list = state.listing_without(&[], &std::collections::BTreeSet::new());
    assert!(list.contains("small.png  attachment"), "{list}");
    assert!(!list.contains("huge.png"), "{list}");
    assert_eq!(
        state.meaning("huge.png"),
        Some(Meaning::Oversized(lh_core::value::VALUE_LIMIT + 1))
    );
}

#[test]
fn attachment_bindings_survive_compaction_edit_and_respect_rewind() {
    let mut state = one_turn();
    let before = state.next() - 1;

    let mut message = User {
        content: "look".into(),
        ..User::default()
    };
    message.files.push(
        Media::new(
            MediaKind::Png,
            4096,
            Some((100, 100)),
            lh_core::value::Id::try_from("ab".repeat(32)).unwrap(),
        )
        .unwrap()
        .named("clip-1.png".into())
        .unwrap(),
    );
    // An unloadable name (spaces) must never be advertised in `/`.
    message.files.push(
        Media::new(
            MediaKind::Png,
            4096,
            Some((100, 100)),
            lh_core::value::Id::try_from("cd".repeat(32)).unwrap(),
        )
        .unwrap()
        .named("Screenshot 2026.png".into())
        .unwrap(),
    );
    let expected = message.files[0].value_ref().unwrap();

    state.apply(&record(started(2))).unwrap();
    state
        .apply(&Record::Message {
            message: Box::new(message.into()),
            input: None,
            completions: Vec::new(),
        })
        .unwrap();
    let after_attach = state.next() - 1;
    state
        .apply(&Record::Message {
            message: Box::new(Message::assistant("seen".into())),
            input: None,
            completions: Vec::new(),
        })
        .unwrap();
    state.apply(&record(done(2))).unwrap();
    let after_turn = state.next() - 1;

    // Compaction / edit drops the old user message from active context, yet
    // the attachment binding remains reachable by `load` and listed in `/`.
    let edit = Record::Edit(lh_session::record::Edit {
        kind: lh_session::record::EditKind::Compaction,
        entries: vec![lh_session::record::Entry::New(Box::new(Message::user(
            "fresh".into(),
        )))],
        frame: None,
    });
    state.apply(&edit).unwrap();
    assert_eq!(
        state.meaning("clip-1.png"),
        Some(Meaning::Value(expected.clone()))
    );
    let list = state.listing_without(&[], &std::collections::BTreeSet::new());
    assert!(list.contains("clip-1.png  attachment"), "{list}");
    assert!(!list.contains("Screenshot 2026.png"), "{list}");

    // Rewinding before the attachment removes it.
    state.apply(&Record::Rewind { to: before }).unwrap();
    assert_eq!(state.meaning("clip-1.png"), None);

    // Rewinding back after the attachment restores it.
    state.apply(&Record::Rewind { to: after_turn }).unwrap();
    assert_eq!(state.meaning("clip-1.png"), Some(Meaning::Value(expected)));
    let _ = after_attach;
}

#[test]
fn media_only_input_is_accepted_and_gives_opening_fallback() {
    let mut state = State::default();
    take(
        &mut state,
        json!([
            {"type": "session", "version": VERSION, "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
             "directory": "/", "created_ms": 1},
            {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
             "model": "m", "max_tokens": null, "instructions": "be brief",
             "tools": [], "extra_body": null, "cache_ttl": null},
        ]),
    );

    // Empty text with no files is still refused.
    let empty = Record::Input(lh_session::record::Accepted {
        id: 1,
        client: "0123456789abcdef".into(),
        key: 1,
        text: String::new(),
        own: None,
        files: Vec::new(),
        origin: lh_core::record::InputOrigin::View,
        at_ms: Wall::from_millis(10),
    });
    assert!(state.apply(&empty).is_err());

    // Empty text with a valid attached file is accepted and sets `opening`.
    let media = Media::new(
        MediaKind::Png,
        4096,
        Some((100, 100)),
        lh_core::value::Id::try_from("ab".repeat(32)).unwrap(),
    )
    .unwrap()
    .named("diagram.png".into())
    .unwrap();
    let with_file = Record::Input(lh_session::record::Accepted {
        id: 1,
        client: "0123456789abcdef".into(),
        key: 1,
        text: String::new(),
        own: None,
        files: vec![media.clone()],
        origin: lh_core::record::InputOrigin::View,
        at_ms: Wall::from_millis(10),
    });
    state.apply(&with_file).unwrap();
    state.apply(&record(started(1))).unwrap();
    let msg = Message::User(User {
        files: vec![media],
        ..User::default()
    });
    state
        .apply(&Record::Message {
            message: Box::new(msg),
            input: Some(1),
            completions: Vec::new(),
        })
        .unwrap();
    assert_eq!(state.glance().opening.as_deref(), Some("diagram.png"));
}
