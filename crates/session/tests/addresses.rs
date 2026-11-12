//! Address facts are folded once and survive replay, authoring and rewinds.
mod common;
use common::*;
use lh_core::{
    conversation::{Call, Message, Role, Status, ToolResult},
    media::{Kind, Media},
};
use lh_session::{
    fold::{Addresses, State},
    machine::{Effect, Input},
    record::{Edit, EditKind, Entry, Record},
};
use serde_json::{Value, json};

/// Declares a shell call with real parsed arguments.
fn call(id: &str, args: Value) -> Call {
    Call::shell(id.into(), args.to_string())
}

/// Appends a tool batch through the machine, not directly into its state.
fn batch(session: &mut Session, calls: Vec<Call>) {
    let mut message = Message::text(Role::Assistant, String::new());
    message.tool_calls = calls;
    session.reply(said(message));
}

/// Returns the file the worker actually published, rather than inferring one.
fn output(session: &mut Session, id: &str, number: usize) {
    let mut result = ToolResult::new(Status::Exited);
    result.artifact = Some(format!("tool-{number}.bin"));
    let message = Message::tool(id.into(), result, "output".into());
    session.feed(Input::Ran {
        call: id.into(),
        ran: Ok(Box::new(message)),
    });
}

/// A reused store name in one batch resolves to the preceding declaration only.
fn saved() -> Vec<Record> {
    let mut session = Session::new(auto());
    session.prompt("go");
    batch(
        &mut session,
        vec![
            call("first", json!({"command": "first", "store": "x"})),
            call(
                "second",
                json!({"command": "second", "load": "x", "store": "x"}),
            ),
            call("third", json!({"load": "x"})),
        ],
    );
    output(&mut session, "first", 0);
    assert_eq!(
        session.machine.state().addresses("second"),
        Some(Addresses {
            number: 1,
            load: Some("tool-0.bin".into()),
        })
    );
    output(&mut session, "second", 1);
    assert_eq!(
        session.machine.state().addresses("third"),
        Some(Addresses {
            number: 2,
            load: Some("tool-1.bin".into()),
        })
    );
    session.ran("third", Status::Exited);
    session.reply(answer("done"));
    session.log
}

#[test]
fn live_and_replayed_prefixes_have_identical_addresses() {
    let log = saved();
    let mut live = State::default();

    for (index, record) in log.iter().enumerate() {
        live.apply(record).unwrap();
        let replayed = State::replay(&log[..=index]).unwrap();

        for name in ["first", "second", "third", "missing"] {
            assert_eq!(
                live.addresses(name),
                replayed.addresses(name),
                "record {index}: {name}"
            );
        }
    }

    assert_eq!(live.addresses("first").unwrap().number, 0);
    assert_eq!(live.addresses("second").unwrap().number, 1);
    assert_eq!(live.addresses("third").unwrap().number, 2);
}

#[test]
fn authored_outputs_and_attachments_resolve_without_execution_ordinals() {
    let mut log = saved();
    let file = Media {
        kind: Kind::Pdf,
        bytes: 1,
        width: 0,
        height: 0,
        sha256: "a".repeat(64),
        name: Some("note.pdf".into()),
    };
    let mut user = Message::text(Role::User, "attachment".into());
    user.files.push(file.clone());
    let mut assistant = Message::text(Role::Assistant, String::new());
    assistant.tool_calls.push(call(
        "authored",
        json!({"command": "true", "store": "edited"}),
    ));
    let mut result = ToolResult::new(Status::Exited);
    result.artifact = Some("tool-0.bin".into());
    let result = Message::tool("authored".into(), result, "kept".into());
    log.push(Record::Edit(Edit {
        kind: EditKind::Manual,
        entries: vec![user, assistant, result]
            .into_iter()
            .map(|message| Entry::New(Box::new(message)))
            .collect(),
        frame: None,
    }));

    let mut session = Session::resumed(auto(), log);
    assert!(session.machine.state().addresses("authored").is_none());
    session.prompt("load them");
    batch(
        &mut session,
        vec![
            call("edited", json!({"load": "edited"})),
            call("attached", json!({"load": "note.pdf"})),
            call("numeric", json!({"load": "0"})),
        ],
    );

    for (id, number, load) in [
        ("edited", 3, "tool-0.bin".to_owned()),
        ("attached", 4, file.file()),
        ("numeric", 5, "tool-0.bin".to_owned()),
    ] {
        let address = session.machine.state().addresses(id).unwrap();
        assert_eq!(
            address,
            Addresses {
                number,
                load: Some(load)
            }
        );
    }

    let request = session
        .effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Run(request) => Some((**request).clone()),
            _ => None,
        })
        .unwrap();
    let addressed = request.addressed(session.machine.state()).unwrap();
    assert_eq!(addressed.addresses.number, 3);
    assert_eq!(addressed.addresses.load.as_deref(), Some("tool-0.bin"));
    let replayed = State::replay(&session.log).unwrap();
    assert_eq!(
        replayed.addresses("attached"),
        session.machine.state().addresses("attached")
    );
}

#[test]
fn edits_and_rewinds_restore_aliases_but_never_reuse_call_ordinals() {
    let mut log = saved();
    let to = log.len() as u64 - 1;
    log.push(Record::Edit(Edit {
        kind: EditKind::Manual,
        entries: vec![Entry::New(Box::new(Message::text(
            Role::User,
            "replacement".into(),
        )))],
        frame: None,
    }));
    let mut edited = Session::resumed(auto(), log);
    edited.prompt("go");
    batch(&mut edited, vec![call("after", json!({"load": "x"}))]);
    assert_eq!(
        edited.machine.state().addresses("after"),
        Some(Addresses {
            number: 3,
            load: None
        })
    );
    edited.ran("after", Status::Exited);
    edited.reply(answer("done"));
    edited.log.push(Record::Rewind { to });

    let mut restored = Session::resumed(auto(), edited.log);
    restored.keys = 200;
    restored.prompt("go again");
    batch(&mut restored, vec![call("restored", json!({"load": "x"}))]);
    assert_eq!(
        restored.machine.state().addresses("restored"),
        Some(Addresses {
            number: 4,
            load: Some("tool-1.bin".into()),
        })
    );
    assert_eq!(
        State::replay(&restored.log).unwrap().addresses("restored"),
        restored.machine.state().addresses("restored")
    );
}

#[test]
fn refused_declarations_reserve_nothing_and_mounts_are_not_artifacts() {
    let mut state = State::replay(&saved()).unwrap();
    let mut message = Message::text(Role::Assistant, String::new());
    message
        .tool_calls
        .push(call("refused", json!({"command": "true"})));
    let record = Record::Message {
        message: Box::new(message),
        input: None,
    };
    assert!(state.apply(&record).is_err());
    assert!(state.addresses("refused").is_none());

    let mut session = Session::resumed(auto(), saved());
    session.prompt("mount");
    batch(
        &mut session,
        vec![call("mounted", json!({"load": "ROOT/file"}))],
    );
    assert_eq!(
        session.machine.state().addresses("mounted"),
        Some(Addresses {
            number: 3,
            load: None
        })
    );
}
