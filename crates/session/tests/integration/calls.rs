//! One call at a time through plan, freeze, gate, decide, run and result.
use super::common::*;
use lh_client::record::{Outcome, Record};
use lh_core::{
    conversation::{
        Assistant, Call, End, Message, PROMPT_LIMIT, SPAWN_FAILED, Skip, Status, ToolMessage,
        ToolResult, User,
    },
    media::{Kind as MediaKind, Media},
    policy::{Action, Approval},
    value::{Id, Kind, Load, Ref},
};
use lh_session::{
    fold::State,
    machine::{Config, Effect, Input, Job, Outside, Ruling},
};
use serde_json::{Value, json};

fn call(id: &str, arguments: Value) -> Call {
    Call::shell(id.into(), arguments.to_string())
}

fn reply(session: &mut Session, calls: Vec<Call>) {
    session.reply(said(Assistant {
        tool_calls: calls,
        ..Assistant::text(String::new())
    }));
}

/// A reference whose digest is `byte` repeated: enough to tell values apart.
fn value(byte: u8) -> Ref {
    Ref {
        id: Id::of(&[byte; 32]),
        kind: Kind::Bytes,
        bytes: byte.into(),
        media: None,
        partial: false,
        lines: None,
    }
}

/// The target's answer: it exited, with this value or with none.
fn exited(session: &mut Session, call: &str, value: Option<Ref>) {
    let result = ToolResult {
        value,
        ..ToolResult::exited(0)
    };
    let message = ToolMessage::new(call.into(), result, "shown".into());

    session.feed(Input::Ran {
        call: call.into(),
        ran: Ok(Box::new(message)),
    });
}

/// The job the machine last handed to a target, taken off the effects.
fn job(session: &mut Session) -> Job {
    let index = (session.effects.iter())
        .rposition(|effect| matches!(effect, Effect::Run(_)))
        .expect("a call was handed to its target");
    let Effect::Run(job) = session.effects.remove(index) else {
        unreachable!()
    };

    *job
}

fn result<'a>(session: &'a Session, id: &str) -> &'a ToolResult {
    let found = session.log.iter().find_map(|record| match record {
        Record::Message { message, .. } if message.tool_call_id() == Some(id) => message.result(),
        _ => None,
    });

    found.expect("the call has a result")
}

fn policy<'a>(session: &'a Session, id: &str) -> Option<&'a lh_core::record::PolicyRecord> {
    session.log.iter().find_map(|record| match record {
        Record::Policy(policy) if policy.tool_call_id == id => Some(policy),
        _ => None,
    })
}

fn stdin(name: &str, value: Ref) -> Load {
    Load {
        slot: "stdin".into(),
        name: name.into(),
        value,
    }
}

/// Recovers a log as the next process would find it.
fn recovered(config: Config, log: Vec<Record>) -> Session {
    let mut session = Session::resumed(config, log);
    let effects = session.machine.recover(session.now());
    session.take(effects);

    session
}

#[test]
fn each_call_is_decided_run_and_answered_before_the_next_is_looked_at() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("a", json!({"command": "one"})),
            call("b", json!({"command": "two"})),
        ],
    );

    // The decision is appended and synced before the target is asked.
    let tail: Vec<&str> = (session.effects.iter().rev().take(3).rev())
        .map(|effect| match effect {
            Effect::Append(record) if matches!(**record, Record::Policy(_)) => "policy",
            Effect::Sync => "sync",
            Effect::Run(_) => "run",
            _ => "other",
        })
        .collect();
    assert_eq!(tail, ["policy", "sync", "run"]);

    assert_eq!(job(&mut session).ordinal, 0);
    assert!(policy(&session, "b").is_none(), "b is not decided yet");

    exited(&mut session, "a", None);
    assert_eq!(job(&mut session).ordinal, 1);
    exited(&mut session, "b", None);
    session.reply(answer("done"));

    assert_eq!(
        session.kinds()[4..9],
        [
            "message:assistant",
            "policy:allow",
            "message:tool:exited",
            "policy:allow",
            "message:tool:exited",
        ]
    );
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn a_load_is_frozen_to_the_value_its_name_means_when_the_call_is_taken() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("first", json!({"command": "first", "store": "x"})),
            call(
                "second",
                json!({"command": "second", "load": "x", "store": "x"}),
            ),
            call("third", json!({"command": "third", "load": "x"})),
            call("fourth", json!({"command": "fourth", "load": "1"})),
        ],
    );

    assert!(job(&mut session).loads.is_empty());
    exited(&mut session, "first", Some(value(1)));

    // The second call reads what the first stored, not what it will store.
    assert_eq!(job(&mut session).loads, [stdin("x", value(1))]);
    exited(&mut session, "second", Some(value(2)));

    assert_eq!(job(&mut session).loads, [stdin("x", value(2))]);
    exited(&mut session, "third", None);

    // A number is the value of the call with that ordinal.
    assert_eq!(job(&mut session).loads, [stdin("1", value(2))]);
    exited(&mut session, "fourth", None);

    // The log says what each call was given, and replays to the same names.
    assert_eq!(
        policy(&session, "second").unwrap().loads,
        [stdin("x", value(1))]
    );
    assert_eq!(
        policy(&session, "third").unwrap().loads,
        [stdin("x", value(2))]
    );
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn the_result_line_binds_the_stored_name_and_only_to_a_value() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("kept", json!({"command": "one", "store": "x"})),
            call("empty", json!({"command": "two", "store": "y"})),
            call("plain", json!({"command": "three"})),
        ],
    );

    // The target names nothing: the machine binds.
    exited(&mut session, "kept", Some(value(1)));
    exited(&mut session, "empty", None);
    exited(&mut session, "plain", Some(value(3)));

    assert_eq!(result(&session, "kept").bound.as_deref(), Some("x"));
    assert_eq!(result(&session, "empty").bound, None);
    assert_eq!(result(&session, "plain").bound, None);

    let state = State::replay(&session.log).unwrap();
    assert!(state.meaning("x").is_some());
    assert!(state.meaning("y").is_none());
    assert!(state.meaning("2").is_some());
}

#[test]
fn a_name_whose_call_produced_no_value_is_refused_for_the_rest_of_the_reply() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![call("old", json!({"command": "old", "store": "x"}))],
    );
    exited(&mut session, "old", Some(value(1)));

    reply(
        &mut session,
        vec![
            call("fails", json!({"command": "new", "store": "x"})),
            call("reads", json!({"command": "use", "load": "x"})),
            call("again", json!({"command": "new", "store": "x"})),
            call("fresh", json!({"command": "use", "load": "x"})),
        ],
    );
    exited(&mut session, "fails", None);

    // Not yesterday's x: the call is answered without a decision or a target.
    assert_eq!(result(&session, "reads").end.skip(), Some(Skip::Invalid));
    assert!(policy(&session, "reads").is_none());

    // A later call of the reply that does store it makes it readable again.
    exited(&mut session, "again", Some(value(2)));
    assert_eq!(job(&mut session).loads, [stdin("x", value(2))]);
    exited(&mut session, "fresh", None);

    // In the next reply the name means what the log binds: nothing was unbound.
    reply(
        &mut session,
        vec![
            call("unplannable", json!({"store": "x"})),
            call("refused", json!({"command": "use", "load": "x"})),
        ],
    );
    assert_eq!(
        result(&session, "unplannable").end.skip(),
        Some(Skip::Invalid)
    );
    assert_eq!(result(&session, "refused").end.skip(), Some(Skip::Invalid));

    reply(
        &mut session,
        vec![call("later", json!({"command": "use", "load": "x"}))],
    );
    assert_eq!(job(&mut session).loads, [stdin("x", value(2))]);
}

#[test]
fn a_listing_of_the_reply_names_no_value_under_a_name_it_refused() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![call("old", json!({"command": "old", "store": "x"}))],
    );
    exited(&mut session, "old", Some(value(1)));

    reply(
        &mut session,
        vec![
            call("fails", json!({"command": "new", "store": "x"})),
            call("list", json!({"load": "/"})),
            call("reads", json!({"command": "use", "load": "x"})),
        ],
    );
    exited(&mut session, "fails", None);

    // x holds nothing in this reply, so the list does not offer the value the
    // log has under it: what a load would be refused is not advertised.
    let list = "0  1 byte, not text  shell {\"command\":\"old\",\"store\":\"x\"}\nROOT/\n/chat  the conversation, cut to fit; /chat/N  turn N whole\n/log  session log (JSONL)\n";
    assert_eq!(sources(&session), [Outside::Text(list.into())]);

    session.feed(Input::Frozen {
        call: "list".into(),
        frozen: Ok(vec![value(9)]),
    });
    job(&mut session);
    exited(&mut session, "list", None);

    // The refusal is the reply's, not the log's: the load is still refused,
    // and the binding the list left out is still there.
    assert_eq!(result(&session, "reads").end.skip(), Some(Skip::Invalid));
    assert!(State::replay(&session.log).unwrap().meaning("x").is_some());
}

#[test]
fn a_name_that_means_nothing_is_answered_without_a_decision_or_a_target() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("unbound", json!({"command": "use", "load": "never"})),
            call("ahead", json!({"command": "use", "load": "1"})),
            call("valueless", json!({"command": "use", "load": "0"})),
        ],
    );

    for id in ["unbound", "ahead", "valueless"] {
        assert_eq!(result(&session, id).end.skip(), Some(Skip::Invalid), "{id}");
        assert!(policy(&session, id).is_none(), "{id}");
    }
    assert!(!session.has(|effect| matches!(effect, Effect::Run(_))));
}

#[test]
fn a_host_that_froze_another_count_than_it_was_asked_runs_nothing() {
    for frozen in [vec![], vec![value(1), value(2)]] {
        let mut session = Session::new(auto());
        session.prompt("go");
        reply(&mut session, vec![call("list", json!({"load": "/"}))]);
        assert_eq!(sources(&session).len(), 1);

        session.feed(Input::Frozen {
            call: "list".into(),
            frozen: Ok(frozen),
        });

        assert_eq!(result(&session, "list").end.skip(), Some(Skip::Invalid));
        assert!(policy(&session, "list").is_none());
        assert!(!session.has(|effect| matches!(effect, Effect::Run(_))));
    }
}

#[test]
fn loads_that_are_too_much_together_are_refused_before_any_decision() {
    let mut session = Session::new(auto());
    session.prompt("go");

    let names = ["0", "1", "2", "3", "4"];
    reply(
        &mut session,
        names.map(|id| call(id, json!({"command": id}))).into(),
    );
    for (id, byte) in names.into_iter().zip(1..) {
        let big = Ref {
            bytes: lh_core::value::VALUE_LIMIT,
            ..value(byte)
        };
        job(&mut session);
        exited(&mut session, id, Some(big));
    }

    // Each fits; five of them are over what one call takes.
    reply(
        &mut session,
        vec![
            call("four", json!({"command": "use", "load": names[..4]})),
            call("five", json!({"command": "use", "load": names})),
        ],
    );
    assert_eq!(job(&mut session).loads.len(), 4);
    exited(&mut session, "four", None);

    assert_eq!(result(&session, "five").end.skip(), Some(Skip::Invalid));
    assert!(policy(&session, "five").is_none());
    assert!(!session.has(|effect| matches!(effect, Effect::Run(_))));
}

/// A session whose prompt carried the attachment `note.pdf`.
fn attached() -> (Session, Media) {
    let file = Media::new(
        MediaKind::Pdf,
        1,
        None,
        lh_core::value::Id::try_from("a".repeat(64)).unwrap(),
    )
    .unwrap()
    .named("note.pdf".into())
    .unwrap();
    let user = Message::User(User {
        content: "see the note".into(),
        files: vec![file.clone()],
        own: None,
    });

    let mut log = opening();
    log.extend([
        serde_json::from_value(json!({"type": "started", "turn": 1, "at_ms": 2})).unwrap(),
        Record::Message {
            message: Box::new(user),
            input: None,
            completions: Vec::new(),
        },
        Record::Message {
            message: Box::new(Message::assistant("seen".into())),
            input: None,
            completions: Vec::new(),
        },
        serde_json::from_value(json!({"type": "done", "turn": 1, "outcome": "completed",
            "timing": {"total_ms": 0, "ended_unix_ms": 9, "by_phase": {}}}))
        .unwrap(),
    ]);

    (
        Session::resumed(config(json!({"shell": ["judge"]})), log),
        file,
    )
}

fn sources(session: &Session) -> Vec<Outside> {
    let found = session.effects.iter().find_map(|effect| match effect {
        Effect::Freeze { sources, .. } => Some(sources.clone()),
        _ => None,
    });

    found.expect("the host was asked to freeze")
}

#[test]
fn an_attachment_in_objects_resolves_directly_without_freeze_and_enforces_value_limit() {
    let (mut session, file) = attached();
    let expected = file
        .value_ref()
        .expect("attachment fits within VALUE_LIMIT");
    session.prompt("use it");
    reply(
        &mut session,
        vec![call("c", json!({"command": "wc", "load": "note.pdf"}))],
    );

    // Already in `objects/`: resolves directly to `Consult` with no `Freeze`.
    assert!(!session.has(|effect| matches!(effect, Effect::Freeze { .. })));
    let input = session.effects.iter().find_map(|effect| match effect {
        Effect::Consult { input, .. } => Some(input.clone()),
        _ => None,
    });
    let loads = json!([stdin("note.pdf", expected.clone())]);
    assert_eq!(input.unwrap()["loads"], loads);

    session.feed(Input::Ruled {
        call: "c".into(),
        ruling: Ok(Ruling {
            action: Action::Allow,
            why: None,
        }),
    });

    assert_eq!(
        policy(&session, "c").unwrap().loads,
        [stdin("note.pdf", expected.clone())]
    );
    assert_eq!(job(&mut session).loads, [stdin("note.pdf", expected)]);
    assert!(State::replay(&session.log).is_ok());

    // An oversized attachment (> VALUE_LIMIT) is refused cleanly without freeze or consult.
    let big = lh_core::value::VALUE_LIMIT as usize + 1;
    let big = Media::new(file.kind(), big, None, file.id().clone());
    let big = big.unwrap().named("huge.pdf".into()).unwrap();
    let mut session = Session::new(auto());
    session.feed(Input::Prompt {
        attended: true,
        client: CLIENT.into(),
        key: 1,
        text: "look".into(),
        own: None,
        files: vec![big],
        origin: lh_core::record::InputOrigin::View,
        grant: None,
    });
    reply(
        &mut session,
        vec![call("over", json!({"command": "wc", "load": "huge.pdf"}))],
    );
    assert!(!session.has(|effect| matches!(effect, Effect::Freeze { .. })));
    assert!(!session.has(|effect| matches!(effect, Effect::Consult { .. })));
    let tool = session
        .log
        .iter()
        .find_map(|r| match r {
            Record::Message { message, .. } if message.tool_call_id() == Some("over") => {
                message.content()
            }
            _ => None,
        })
        .expect("refused tool message");
    assert!(tool.contains("over the 16 MiB load limit"), "{tool}");
}

#[test]
fn a_mounted_file_is_frozen_by_its_spelling_and_a_failed_snapshot_runs_nothing() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("gone", json!({"command": "wc", "load": "ROOT/missing"})),
            call("next", json!({"command": "true"})),
        ],
    );

    assert_eq!(sources(&session), [Outside::Mounted("ROOT/missing".into())]);

    session.feed(Input::Frozen {
        call: "gone".into(),
        frozen: Err("ROOT/missing does not exist".into()),
    });

    let gone = result(&session, "gone");
    assert_eq!(gone.end.skip(), Some(Skip::Invalid));
    assert_eq!(why(gone), Some("ROOT/missing does not exist"));
    assert!(policy(&session, "gone").is_none());

    // It was that call's mistake: the reply goes on.
    assert_eq!(job(&mut session).request.call(), "next");
}

#[test]
fn the_root_loads_as_the_list_of_what_a_load_can_name_now() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("made", json!({"command": "make\nall", "store": "build"})),
            call("none", json!({"command": "true"})),
            call("list", json!({"load": "/"})),
        ],
    );

    let text = Ref {
        lines: Some(2),
        ..value(7)
    };
    job(&mut session);
    exited(&mut session, "made", Some(text));
    job(&mut session);
    exited(&mut session, "none", None);

    // What produced a value by its number and what the call was, the name
    // it was stored under, the mounts: the text is the session's, and the
    // host only keeps it.
    let list = "0  7 bytes, 2 lines  shell {\"command\":\"make\\nall\",\"store\":\"build\"}\n\
                build  7 bytes, 2 lines\n\
                ROOT/\n\
                /chat  the conversation, cut to fit; /chat/N  turn N whole\n\
                /log  session log (JSONL)\n";
    assert_eq!(sources(&session), [Outside::Text(list.into())]);

    session.feed(Input::Frozen {
        call: "list".into(),
        frozen: Ok(vec![value(9)]),
    });
    let loads = job(&mut session).loads;
    assert_eq!((loads[0].name.as_str(), &loads[0].value), ("/", &value(9)));
    assert!(State::replay(&session.log).is_ok());

    // A directory of a mount is the host's to list, by its spelling.
    for name in ["ROOT/", "ROOT/skill/"] {
        let mut session = Session::new(auto());
        session.prompt("go");
        reply(&mut session, vec![call("c", json!({"load": name}))]);

        assert_eq!(sources(&session), [Outside::Mounted(name.into())]);
    }
}

#[test]
fn the_chat_reads_as_text_the_session_makes_of_its_log() {
    let mut session = Session::new(auto());
    session.prompt("first");
    session.reply(answer("one"));
    session.prompt("second");
    reply(
        &mut session,
        vec![
            call("made", json!({"command": "cd /w && make"})),
            call("chat", json!({"read": "/chat"})),
            call("turn", json!({"read": "/chat/2"})),
            call("none", json!({"read": "/chat/7"})),
            call("zero", json!({"load": "/chat/02"})),
        ],
    );
    job(&mut session);
    exited(&mut session, "made", None);

    // Every turn's messages, and of the turn that runs how far it is.
    let chat = "[1] user: first\n[1] assistant: one\n\n[2] user: second\n[2] 5 calls so far";
    assert_eq!(sources(&session), [Outside::Text(chat.into())]);
    session.effects.clear();
    session.feed(Input::Frozen {
        call: "chat".into(),
        frozen: Ok(vec![value(3)]),
    });
    job(&mut session);
    exited(&mut session, "chat", Some(value(3)));

    // A turn whole: a line for each call, by the number that reads what it
    // gave, and how it ended where it has.
    let turn = "[2] user:\nsecond\n   \
                0  cd /w && make  → exit 0, 0 B\n   \
                1  read /chat  → exit 0, 0 B\n   \
                2  read /chat/2  → no result\n   \
                3  read /chat/7  → no result\n   \
                4  read /chat/02  → no result\n";
    assert_eq!(sources(&session), [Outside::Text(turn.into())]);
    session.feed(Input::Frozen {
        call: "turn".into(),
        frozen: Ok(vec![value(4)]),
    });
    job(&mut session);
    exited(&mut session, "turn", Some(value(4)));

    // A turn the chat has none of is answered with those it has, and a
    // spelling that is no number names nothing.
    let none = why(result(&session, "none")).unwrap();
    assert_eq!(
        none,
        "\"/chat/7\" is no turn of the chat: it has turns 1 to 2"
    );
    let zero = why(result(&session, "zero")).unwrap();
    assert!(
        zero.starts_with("read must be a stored output's name"),
        "{zero}"
    );
}

#[test]
fn a_stop_while_a_file_freezes_leaves_the_call_undecided() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("c", json!({"command": "wc", "load": "ROOT/file"})),
            call("d", json!({"command": "true"})),
        ],
    );

    session.feed(Input::Stop);
    assert!(
        session
            .log
            .iter()
            .all(|record| !matches!(record, Record::Done(_)))
    );

    session.feed(Input::Frozen {
        call: "c".into(),
        frozen: Ok(vec![value(7)]),
    });

    for id in ["c", "d"] {
        assert_eq!(result(&session, id).end.skip(), Some(Skip::NotRun));
        assert!(policy(&session, id).is_none());
    }
    assert!(!session.has(|effect| matches!(effect, Effect::Run(_))));
    assert_eq!(outcome(&session), Outcome::Cancelled);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn a_halt_leaves_the_calls_after_it_without_a_policy_line() {
    // Nobody can answer the ask.
    let mut unattended = Session::new({
        let mut config = config(json!({}));
        config.grant.tree.attended = false;
        config
    });
    unattended.prompt("go");
    reply(
        &mut unattended,
        vec![
            call("asks", json!({"command": "one"})),
            call("after", json!({"command": "two"})),
        ],
    );

    assert_eq!(
        policy(&unattended, "asks").unwrap().decision,
        Some(Action::Ask)
    );
    assert_eq!(
        result(&unattended, "asks").end.skip(),
        Some(Skip::ApprovalRequired)
    );
    assert!(policy(&unattended, "after").is_none());
    assert_eq!(result(&unattended, "after").end.skip(), Some(Skip::NotRun));
    assert_eq!(outcome(&unattended), Outcome::ApprovalRequired);

    // The user stops instead of answering.
    let mut stopped = Session::new(config(json!({})));
    stopped.prompt("go");
    reply(
        &mut stopped,
        vec![
            call("asks", json!({"command": "one"})),
            call("after", json!({"command": "two"})),
        ],
    );
    stopped.feed(Input::Stop);

    let asked = policy(&stopped, "asks").unwrap();
    assert_eq!(asked.approval, Some(Approval::Cancelled));
    assert_eq!(result(&stopped, "asks").end.skip(), Some(Skip::NotRun));
    assert!(policy(&stopped, "after").is_none());
    assert_eq!(outcome(&stopped), Outcome::Cancelled);

    // An answer that cancels stops it as well, and its words are nobody's.
    let mut cancelled = Session::new(config(json!({})));
    cancelled.prompt("go");
    reply(
        &mut cancelled,
        vec![
            call("asks", json!({"command": "one"})),
            call("after", json!({"command": "two"})),
        ],
    );
    cancelled.feed(Input::Answer {
        call: "asks".into(),
        approval: Approval::Cancelled,
        note: Some("never mind".into()),
    });

    let asked = result(&cancelled, "asks");
    assert_eq!(asked.end.skip(), Some(Skip::NotRun));
    assert_eq!(asked, result(&stopped, "asks"));
    assert!(policy(&cancelled, "after").is_none());
    assert_eq!(outcome(&cancelled), Outcome::Cancelled);

    // A decline is an answer: the reply goes on.
    let mut declined = Session::new(config(json!({})));
    declined.prompt("go");
    reply(
        &mut declined,
        vec![
            call("asks", json!({"command": "one"})),
            call("after", json!({"command": "two"})),
        ],
    );
    declined.feed(Input::Answer {
        call: "asks".into(),
        approval: Approval::Deny,
        note: None,
    });

    assert_eq!(result(&declined, "asks").end.skip(), Some(Skip::Declined));
    assert!(declined.machine.asked().is_some(), "the next call asks");

    for session in [&unattended, &stopped] {
        assert!(State::replay(&session.log).is_ok());
    }
}

#[test]
fn a_decline_in_words_is_what_the_model_reads_of_the_call() {
    let mut session = Session::new(config(json!({})));
    session.prompt("go");

    let ids = ["worded", "plain", "long", "allowed"];
    let batch = ids.map(|id| call(id, json!({"command": id})));
    reply(&mut session, batch.into());

    let mut answer = |call: &str, approval, note: Option<String>| {
        session.feed(Input::Answer {
            call: call.into(),
            approval,
            note,
        });
    };
    answer("worded", Approval::Deny, Some("use rg instead".into()));
    answer("plain", Approval::Deny, None);
    answer("long", Approval::Deny, Some("x".repeat(PROMPT_LIMIT + 1)));
    answer("allowed", Approval::AllowOnce, Some("go on".into()));

    let read = |id: &str| {
        let found = session.log.iter().find_map(|record| match record {
            Record::Message { message, .. } if message.tool_call_id() == Some(id) => {
                message.content()
            }
            _ => None,
        });

        found.expect("the call has a result")
    };

    // The user's words stand in place of the advice.
    assert_eq!(read("worded"), "not run: the user declined: use rg instead");
    assert_eq!(
        read("plain"),
        "not run: the user declined\ndo not run it another way without asking the user"
    );
    assert_eq!(result(&session, "worded").end.skip(), Some(Skip::Declined));

    // Words past a prompt's bounds are not kept; the decline stands.
    assert_eq!(read("long"), read("plain"));

    // Words with an allow are nobody's.
    assert!(session.runs("allowed"));
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn a_crash_before_the_decision_leaves_a_call_that_never_started() {
    let mut session = Session::new(config(json!({})));
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("a", json!({"command": "one"})),
            call("b", json!({"command": "two"})),
        ],
    );
    assert!(policy(&session, "a").is_none(), "it waits for an answer");

    let recovered = recovered(auto(), session.log);

    for id in ["a", "b"] {
        assert_eq!(result(&recovered, id).end.skip(), Some(Skip::NotRun));
    }
    assert_eq!(outcome(&recovered), Outcome::Failed);
    assert!(State::replay(&recovered.log).is_ok());
}

#[test]
fn a_crash_after_the_decision_leaves_one_call_that_may_have_run() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("a", json!({"command": "one"})),
            call("b", json!({"command": "two"})),
            call("c", json!({"command": "three"})),
        ],
    );
    exited(&mut session, "a", None);
    assert!(session.runs("b"));

    let recovered = recovered(auto(), session.log);

    // It is never run again, and never said to have ended some way.
    assert_eq!(result(&recovered, "a").end.status(), Status::Exited);
    assert_eq!(result(&recovered, "b").end.status(), Status::Interrupted);
    assert_eq!(result(&recovered, "c").end.skip(), Some(Skip::NotRun));
    assert!(!recovered.has(|effect| matches!(effect, Effect::Run(_))));
    assert_eq!(outcome(&recovered), Outcome::Failed);
    assert!(State::replay(&recovered.log).is_ok());
}

#[test]
fn a_crash_after_a_decision_that_let_nothing_through_ends_as_the_decision_says() {
    let mut session = Session::new(config(json!({"shell": {".*": "deny"}})));
    session.prompt("go");
    reply(&mut session, vec![call("a", json!({"command": "one"}))]);

    // The crash came between the policy line and the result line.
    let cut = session
        .log
        .iter()
        .rposition(|record| matches!(record, Record::Policy(_)));
    session.log.truncate(cut.unwrap() + 1);

    let recovered = recovered(auto(), session.log);

    assert_eq!(result(&recovered, "a").end.skip(), Some(Skip::Denied));
    assert!(State::replay(&recovered.log).is_ok());
}

/// A log up to a reply that makes the calls `a` (which stores `x`) and `b`.
fn open_reply() -> Vec<Record> {
    let mut session = Session::new(config(json!({})));
    session.prompt("go");
    reply(
        &mut session,
        vec![
            call("a", json!({"command": "one", "store": "x"})),
            call("b", json!({"command": "two", "load": "x"})),
        ],
    );

    session.log
}

fn record(value: Value) -> Record {
    serde_json::from_value(value).unwrap()
}

fn allow(call: &str) -> Record {
    record(json!({"type": "policy", "tool_call_id": call, "decision": "allow", "approval": null}))
}

fn ran(call: &str, value: Option<Ref>) -> Record {
    let result = ToolResult {
        bound: value.as_ref().map(|_| "x".into()),
        value,
        ..ToolResult::exited(0)
    };

    Record::Message {
        message: Box::new(Message::tool(call.into(), result, "shown".into())),
        input: None,
        completions: Vec::new(),
    }
}

#[test]
fn the_log_refuses_a_result_its_decision_does_not_allow() {
    let log = open_reply();

    // Nothing ran without a decision that let it.
    let mut state = State::replay(&log).unwrap();
    assert!(state.apply(&ran("a", None)).is_err());

    // A denied call did not run, and was not skipped for another reason.
    let deny = record(
        json!({"type": "policy", "tool_call_id": "a", "decision": "deny",
                             "approval": null}),
    );
    state.apply(&deny).unwrap();
    assert!(state.apply(&ran("a", None)).is_err());

    let skipped = |reason: Skip| Record::Message {
        message: Box::new(Message::tool(
            "a".into(),
            ToolResult::skipped(reason, None),
            "shown".into(),
        )),
        input: None,
        completions: Vec::new(),
    };
    assert!(state.apply(&skipped(Skip::NotRun)).is_err());
    assert!(state.apply(&skipped(Skip::Declined)).is_err());
    state.apply(&skipped(Skip::Denied)).unwrap();

    // A decision says something, and an approval answers only an ask.
    let mut state = State::replay(&log).unwrap();
    let undecided = record(
        json!({"type": "policy", "tool_call_id": "a", "decision": null,
                                  "approval": null}),
    );
    let unasked = record(
        json!({"type": "policy", "tool_call_id": "a", "decision": "allow",
                                "approval": "allow_once"}),
    );
    assert!(state.apply(&undecided).is_err());
    assert!(state.apply(&unasked).is_err());
}

#[test]
fn the_log_refuses_a_second_decision_while_a_call_may_be_running() {
    let mut state = State::replay(&open_reply()).unwrap();

    state.apply(&allow("a")).unwrap();
    assert!(state.apply(&allow("b")).is_err());
    assert!(state.apply(&allow("a")).is_err());

    state.apply(&ran("a", Some(value(1)))).unwrap();
    state.apply(&allow("b")).unwrap();
}

#[test]
fn the_log_refuses_a_load_that_is_not_what_its_name_means() {
    let mut state = State::replay(&open_reply()).unwrap();
    state.apply(&allow("a")).unwrap();
    state.apply(&ran("a", Some(value(1)))).unwrap();

    let loading = |name: &str, value: Ref| {
        record(
            json!({"type": "policy", "tool_call_id": "b", "decision": "allow",
                      "approval": null, "loads": [stdin(name, value)]}),
        )
    };

    assert!(
        state.apply(&loading("x", value(2))).is_err(),
        "another value"
    );
    assert!(
        state.apply(&loading("never", value(1))).is_err(),
        "no such name"
    );
    state.apply(&loading("x", value(1))).unwrap();
}

#[test]
fn entering_freeze_and_consult_updates_phase_and_call_label_after_approval() {
    use lh_core::{
        conversation::Call,
        policy::{Action, Approval},
        status::Phase,
    };
    use lh_session::machine::{Effect, Input, Ruling};

    // 1. Approval (call 1) -> declined -> Freeze (call 2 loading a mount):
    //    phase leaves Approval for Tool and updates the label to call 2.
    let mut cfg = config(json!({"shell": {"ls": "ask", "cat": "allow"}}));
    cfg.grant.own.mounts.insert("docs".into());
    let mut session = Session::new(cfg);

    session.prompt("go");
    let mut reply = Assistant::text(String::new());
    reply.tool_calls = vec![
        Call::shell("c1".into(), json!({"command": "ls"}).to_string()),
        Call::shell(
            "c2".into(),
            json!({"command": "cat", "load": "docs/readme.md"}).to_string(),
        ),
    ];
    session.reply(said(reply));

    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.phase, Phase::Approval);
    assert_eq!(status.call.as_deref(), Some("ls"));

    session.effects.clear();
    session.feed(Input::Answer {
        call: "c1".into(),
        approval: Approval::Deny,
        note: None,
    });
    assert!(session.has(|effect| matches!(effect, Effect::Freeze { call, .. } if call == "c2")));
    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.phase, Phase::Tool);
    assert_eq!(status.call.as_deref(), Some("cat"));

    // 2. Approval (call 1) -> declined -> Consult (call 2 with a policy program):
    //    phase leaves Approval for Tool and updates the label to call 2.
    let cfg = config(json!({"shell": {"ls": "ask", "id": ["judge"]}}));
    let mut session = Session::new(cfg);

    session.prompt("go");
    session.reply(calls(&[("c1", "ls"), ("c2", "id")]));

    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.phase, Phase::Approval);
    assert_eq!(status.call.as_deref(), Some("ls"));

    session.effects.clear();
    session.feed(Input::Answer {
        call: "c1".into(),
        approval: Approval::Deny,
        note: None,
    });
    assert!(session.has(|effect| matches!(effect, Effect::Consult { call, .. } if call == "c2")));
    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.phase, Phase::Tool);
    assert_eq!(status.call.as_deref(), Some("id"));

    session.feed(Input::Ruled {
        call: "c2".into(),
        ruling: Ok(Ruling {
            action: Action::Deny,
            why: Some("no".into()),
        }),
    });
}

/// The target's answer: its program did not start.
fn not_started(session: &mut Session, call: &str) {
    let result = ToolResult::new(End::Failed {
        error: SPAWN_FAILED.into(),
        exit: None,
    });
    let message = ToolMessage::new(call.into(), result, "/gone: no such directory".into());

    session.feed(Input::Ran {
        call: call.into(),
        ran: Ok(Box::new(message)),
    });
}

#[test]
fn a_turn_fails_after_three_calls_in_a_row_could_not_start() {
    let ended = |session: &Session| {
        let mut records = session.log.iter();

        records.any(|record| matches!(record, Record::Done(_)))
    };
    let mut session = Session::new(auto());
    session.prompt("go");

    // A call that starts breaks the row.
    for (id, started) in [
        ("a", false),
        ("b", false),
        ("c", true),
        ("d", false),
        ("e", false),
    ] {
        reply(&mut session, vec![call(id, json!({"command": "true"}))]);
        match started {
            true => exited(&mut session, id, None),
            false => not_started(&mut session, id),
        }
        assert!(!ended(&session), "the turn goes on after {id}");
    }

    reply(&mut session, vec![call("f", json!({"command": "true"}))]);
    not_started(&mut session, "f");

    assert_eq!(outcome(&session), Outcome::Failed);
    let done = (session.log.iter().rev())
        .find_map(|record| match record {
            Record::Done(done) => Some(format!("{:?}", done.failure)),
            _ => None,
        })
        .unwrap();
    assert!(done.contains(SPAWN_FAILED), "{done}");
    assert!(done.contains("no such directory"), "{done}");
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn slash_log_loads_the_sessions_own_log_via_outside_log() {
    let mut session = Session::new(auto());
    session.prompt("go");
    reply(
        &mut session,
        vec![call("read_log", json!({"read": "/log"}))],
    );

    assert_eq!(sources(&session), [Outside::Log]);

    session.feed(Input::Frozen {
        call: "read_log".into(),
        frozen: Ok(vec![value(42)]),
    });
    let loads = job(&mut session).loads;
    assert_eq!(
        (loads[0].name.as_str(), &loads[0].value),
        ("/log", &value(42))
    );
    assert!(State::replay(&session.log).is_ok());
}
