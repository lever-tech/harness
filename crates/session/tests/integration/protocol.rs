//! What goes over a connection reads back as it was sent, in a form that
//! is written down here so that it does not change by accident.
use lh_client::{
    protocol::{
        Asked, Attached, Delta, Down, Event, Glance, Launch, Live, Loadable, Offer, Recalled,
        Runtime, Up, Uploaded, UploadedKind, VERSION, WireError,
    },
    record::{Outcome, Record},
    roster::{Brief, Ended},
};
use lh_core::time::Wall;
use lh_core::tool::Builtin;
use lh_core::{
    model::Effort,
    policy::Approval,
    record::Switch,
    status::{Phase, Status},
    usage::UsageTotal,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, from_value, json, to_value};
use std::sync::Arc;

/// The JSON of `value`, which reads back to a value that writes the same.
fn written<T: Serialize + DeserializeOwned>(value: &T) -> Value {
    let json = to_value(value).unwrap();
    let back: T = from_value(json.clone()).unwrap();

    assert_eq!(to_value(&back).unwrap(), json);
    json
}

#[test]
fn every_message_up_reads_back_as_it_was() {
    let session = || "abcd1234/review".to_owned();

    let ups = [
        Up::Hello {
            attended: false,
            version: VERSION,
            client: "00000000000000aa".into(),
            build: String::new(),
        },
        Up::Watch,
        Up::Create {
            auto: false,
            tag: 1,
            profile: "default".into(),
            directory: String::new(),
            shells: Vec::new(),
            model: Some("models/big".into()),
            effort: None,
            archived: false,
        },
        Up::Subscribe {
            session: session(),
            after: None,
        },
        Up::Leave { session: session() },
        Up::Read {
            tag: 2,
            session: session(),
            before: 40,
            limit: 64,
        },
        Up::Prompt {
            tag: 3,
            session: session(),
            key: 3,
            text: "hi".into(),
            load: Vec::new(),
            files: Vec::new(),
        },
        Up::Withdraw {
            session: session(),
            inputs: vec![4, 5],
        },
        Up::Stop {
            session: session(),
            children: false,
        },
        Up::Answer {
            session: session(),
            call: "call-1".into(),
            approval: Approval::AllowOnce,
            note: None,
        },
        Up::Compact {
            session: session(),
            tag: 6,
        },
        Up::Seen {
            session: session(),
            seq: 77,
        },
        Up::Rewind {
            session: session(),
            tag: 8,
            to: 40,
        },
        Up::Set {
            session: session(),
            tag: 9,
            name: Some(String::new()),
            effort: Some(Effort::Default),
            profile: None,
            shell: None,
            switch: None,
            model: None,
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        },
        Up::Profiles { tag: 10 },
        Up::Archive {
            tag: 11,
            session: "abcd1234".into(),
        },
        Up::Restore {
            tag: 12,
            session: "abcd1234".into(),
        },
        Up::Continue {
            session: session(),
            tag: 13,
        },
        Up::Set {
            session: session(),
            tag: 14,
            name: None,
            effort: None,
            profile: Some("review".into()),
            shell: Some(Launch {
                name: "shell".into(),
                words: vec!["/srv/a b".into()],
            }),
            switch: None,
            model: Some("big".into()),
            agent_model: Some("small".into()),
            agent_effort: Some(Some(Effort::Low)),
            agent_max: Some(Some(4)),
        },
        Up::Prompt {
            tag: 15,
            session: session(),
            key: 15,
            text: "as @skill/review/SKILL.md says".into(),
            load: vec!["skill/review/SKILL.md".into()],
            files: vec![Attached {
                id: "a".repeat(64),
                name: "shot.png".into(),
            }],
        },
        Up::Loadable {
            tag: 16,
            profile: "review".into(),
        },
        Up::Recall { tag: 16 },
        Up::Did {
            session: session(),
            what: "zoom".into(),
        },
        Up::Set {
            session: session(),
            tag: 17,
            name: None,
            effort: None,
            profile: None,
            shell: None,
            switch: Some(Box::new(Switch {
                tool: Builtin::Mcp,
                name: "github".into(),
                on: false,
            })),
            model: None,
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        },
        Up::Fork {
            tag: 18,
            session: session(),
            archived: false,
        },
        Up::Delete {
            tag: 19,
            session: "abcd1234".into(),
        },
        Up::Warm {
            tag: 20,
            session: session(),
        },
        Up::Steer { session: session() },
        Up::Upload {
            tag: 21,
            session: session(),
            name: "shot.png".into(),
            data: "iVBORw0KGgo=".into(),
        },
        Up::Draft {
            tag: 23,
            session: session(),
            text: "half a thought".into(),
            caret: 4,
            from: 7,
        },
        Up::Unsent {
            session: session(),
            text: "never sent".into(),
        },
        Up::Models { tag: 22 },
    ];

    for up in &ups {
        let back: Up = from_value(written(up)).unwrap();
        assert_eq!(&back, up);
    }

    assert_eq!(to_value(&ups[1]).unwrap(), json!({"type": "watch"}));
    assert_eq!(
        to_value(&ups[6]).unwrap(),
        json!({"type": "prompt", "tag": 3, "session": "abcd1234/review", "key": 3, "text": "hi"})
    );
    assert_eq!(
        to_value(&ups[9]).unwrap(),
        json!({"type": "answer", "session": "abcd1234/review", "call": "call-1",
               "approval": "allow_once", "note": null})
    );
    assert_eq!(
        to_value(&ups[13]).unwrap(),
        json!({"type": "set", "tag": 9, "session": "abcd1234/review", "name": "",
               "effort": "default", "profile": null, "shell": null, "switch": null})
    );
    assert_eq!(
        to_value(&ups[18]).unwrap(),
        json!({"type": "set", "tag": 14, "session": "abcd1234/review", "name": null,
               "effort": null, "profile": "review", "model": "big",
               "agent_model": "small", "agent_effort": "low", "agent_max": 4,
               "shell": {"name": "shell", "words": ["/srv/a b"]}, "switch": null})
    );
    assert_eq!(
        to_value(&ups[23]).unwrap(),
        json!({"type": "set", "tag": 17, "session": "abcd1234/review", "name": null,
               "effort": null, "profile": null, "shell": null,
               "switch": {"tool": "mcp", "name": "github", "on": false}})
    );

    assert_eq!(
        to_value(&ups[19]).unwrap(),
        json!({"type": "prompt", "tag": 15, "session": "abcd1234/review", "key": 15,
               "text": "as @skill/review/SKILL.md says", "load": ["skill/review/SKILL.md"],
               "files": [{"id": "a".repeat(64), "name": "shot.png"}]})
    );
    assert_eq!(
        to_value(&ups[28]).unwrap(),
        json!({"type": "upload", "tag": 21, "session": "abcd1234/review",
               "name": "shot.png", "data": "iVBORw0KGgo="})
    );
    assert_eq!(
        to_value(&ups[25]).unwrap(),
        json!({"type": "delete", "tag": 19, "session": "abcd1234"})
    );
    assert_eq!(
        to_value(&ups[8]).unwrap(),
        json!({"type": "stop", "session": "abcd1234/review", "children": false})
    );
    assert_eq!(
        to_value(&ups[27]).unwrap(),
        json!({"type": "steer", "session": "abcd1234/review"})
    );
    assert_eq!(
        to_value(&ups[26]).unwrap(),
        json!({"type": "warm", "tag": 20, "session": "abcd1234/review"})
    );
    assert_eq!(
        to_value(&ups[20]).unwrap(),
        json!({"type": "loadable", "tag": 16, "profile": "review"})
    );
    assert_eq!(
        to_value(&ups[21]).unwrap(),
        json!({"type": "recall", "tag": 16})
    );
    assert_eq!(
        to_value(&ups[24]).unwrap(),
        json!({"type": "fork", "tag": 18, "session": "abcd1234/review"})
    );
    assert_eq!(
        to_value(&ups[22]).unwrap(),
        json!({"type": "did", "session": "abcd1234/review", "what": "zoom"})
    );

    assert_eq!(
        to_value(&ups[14]).unwrap(),
        json!({"type": "profiles", "tag": 10})
    );

    assert_eq!(
        to_value(&ups[15]).unwrap(),
        json!({"type": "archive", "tag": 11, "session": "abcd1234"})
    );
    assert_eq!(
        to_value(&ups[16]).unwrap(),
        json!({"type": "restore", "tag": 12, "session": "abcd1234"})
    );
    assert_eq!(
        to_value(&ups[29]).unwrap(),
        json!({"type": "draft", "tag": 23, "session": "abcd1234/review",
               "text": "half a thought", "caret": 4, "from": 7})
    );
    assert_eq!(
        to_value(&ups[30]).unwrap(),
        json!({"type": "unsent", "session": "abcd1234/review", "text": "never sent"})
    );
    assert_eq!(
        to_value(&ups[31]).unwrap(),
        json!({"type": "models", "tag": 22})
    );

    // What a client leaves out is absent.
    let brief = [
        json!({"type": "answer", "session": "a", "call": "c", "approval": "deny"}),
        json!({"type": "set", "tag": 1, "session": "a", "effort": "high"}),
    ];
    for up in brief {
        assert!(from_value::<Up>(up).is_ok());
    }

    let more = json!({"type": "stop", "session": "a", "force": true});
    assert!(from_value::<Up>(more).is_err());
}

#[test]
fn a_new_session_says_where_each_of_its_shells_runs() {
    let create = Up::Create {
        auto: false,
        tag: 1,
        profile: "default".into(),
        directory: "/srv".into(),
        shells: vec![(None, "/w".into()), (Some("db".into()), "/srv/db".into())],
        model: None,
        effort: None,
        archived: false,
    };

    // Each override names a shell, or with no name the profile's first,
    // and the target that shell runs on.
    assert_eq!(
        written(&create),
        json!({"type": "create", "tag": 1, "profile": "default", "directory": "/srv",
               "auto": false, "shells": [[null, "/w"], ["db", "/srv/db"]]})
    );

    // A session that moves none of them says nothing of them, and one that
    // says nothing of them reads as it did.
    let plain = Up::Create {
        auto: false,
        tag: 1,
        profile: "default".into(),
        directory: "/srv".into(),
        shells: Vec::new(),
        model: None,
        effort: None,
        archived: false,
    };
    assert_eq!(
        to_value(&plain).unwrap(),
        json!({"type": "create", "tag": 1, "profile": "default", "directory": "/srv",
               "auto": false})
    );
    let bare: Up = from_value(json!({"type": "create", "tag": 1})).unwrap();
    let expected = Up::Create {
        tag: 1,
        profile: String::new(),
        directory: String::new(),
        shells: Vec::new(),
        auto: false,
        model: None,
        effort: None,
        archived: false,
    };
    assert_eq!(bare, expected);
}

#[test]
fn a_session_put_away_as_it_begins_says_so_on_the_wire() {
    let create = Up::Create {
        auto: false,
        tag: 1,
        profile: "default".into(),
        directory: "/srv".into(),
        shells: Vec::new(),
        model: None,
        effort: None,
        archived: true,
    };
    let fork = Up::Fork {
        tag: 2,
        session: "abcd1234".into(),
        archived: true,
    };

    assert_eq!(
        written(&create)["archived"],
        json!(true),
        "a create says it is put away"
    );
    assert_eq!(written(&fork)["archived"], json!(true));

    // A fork that says nothing is not put away, as it was before the flag.
    let bare: Up = from_value(json!({"type": "fork", "tag": 3, "session": "abcd1234"})).unwrap();
    assert_eq!(
        bare,
        Up::Fork {
            tag: 3,
            session: "abcd1234".into(),
            archived: false,
        }
    );
}

#[test]
fn every_message_down_reads_back_as_it_was() {
    let started = json!({"type": "started", "turn": 1, "at_ms": 2});
    let record: Arc<Record> = Arc::new(from_value(started.clone()).unwrap());

    let status = Status {
        run: 1,
        phase: Phase::Thinking,
        phase_elapsed_ms: 10,
        turn_started_unix_ms: Wall::from_millis(1_700_000_000_000),
        turn_elapsed_ms: 20,
        attempt: 1,
        retry: None,
        call: None,
    };

    let events = [
        Event::Head {
            next: 9,
            glance: Box::new(Glance::default()),
            status: Some(status.clone()),
            runtime: Runtime::default(),
            catchup: Vec::new(),
        },
        Event::Record {
            seq: 9,
            record: record.clone(),
        },
        Event::Live(Live::Delta(Delta::Reasoning("hm".into()))),
        Event::Live(Live::Delta(Delta::Text("hi".into()))),
        Event::Live(Live::Delta(Delta::Call(Some("shell".into())))),
        Event::Live(Live::Dropped),
        Event::Live(Live::Asked {
            call: "call-1".into(),
            why: "rm".into(),
            loads: Vec::new(),
        }),
        Event::Status {
            status: None,
            runtime: Runtime::default(),
        },
        Event::Status {
            status: Some(status),
            runtime: Runtime::default(),
        },
        Event::Fault(WireError::code("IoError")),
        Event::Draft {
            text: "half a thought".into(),
            caret: 4,
            revision: 7,
            by: "abcdef0123456789".into(),
        },
    ];

    let brief = Brief {
        id: "abcd1234".into(),
        saved: true,
        attended: true,
        archived: false,
        name: Some("fix".into()),
        opening: None,
        profile: "default".into(),
        model: "m".into(),
        turns: 2,
        usage: UsageTotal::default(),
        context_tokens: Some(200_000),
        context_used: Some(42_000),
        active_ms: Wall::from_millis(5),
        phase: None,
        call: None,
        ended: Some(Ended {
            seq: 30,
            outcome: Outcome::Completed,
            error: None,
            said: Some("The parser reads".into()),
            resets_ms: None,
            resume_ms: None,
        }),
        seen: None,
        fault: None,
    };

    let mut downs = vec![
        Down::Hello {
            version: VERSION,
            config: None,
        },
        Down::Briefs {
            briefs: vec![brief.clone()],
        },
        Down::Created {
            tag: 1,
            session: "abcd1234".into(),
        },
        Down::Failed {
            tag: 2,
            error: WireError::code("UnknownSession"),
        },
        Down::Page {
            tag: 2,
            session: "abcd1234".into(),
            from: 9,
            records: vec![record],
        },
    ];
    downs.extend(events.map(|event| Down::Event {
        session: "abcd1234".into(),
        event,
    }));
    downs.push(Down::Profiles {
        tag: 3,
        profiles: vec![
            Offer {
                name: "sol".into(),
                efforts: Some(vec![Effort::Low, Effort::High]),
                effort: Some(Effort::High),
                context_tokens: Some(200_000),
                shells: vec!["shell".into(), "box".into()],
                moving_shells: Some(vec!["box".into()]),
            },
            Offer::named("luna"),
        ],
    });
    downs.push(Down::Done { tag: 4 });
    downs.push(Down::Loadable {
        tag: 5,
        files: vec![Loadable {
            name: "skill/review/SKILL.md".into(),
            about: "How a change is reviewed.".into(),
        }],
    });
    downs.push(Down::Recall {
        tag: 6,
        prompts: vec![
            Recalled::sent("go on"),
            Recalled {
                text: "fix the\nlogin".into(),
                unsent: true,
            },
        ],
    });
    downs.push(Down::Deleted {
        sessions: vec!["abcd1234".into(), "abcd1234/review".into()],
    });
    downs.push(Down::Asked {
        session: "abcd1234/review".into(),
        asked: Some(Asked {
            call: lh_core::conversation::Call::shell("c1".into(), r#"{"command":"ls"}"#.into()),
            why: "no shell rule matches: ask".into(),
            loads: Vec::new(),
        }),
    });
    downs.push(Down::Asked {
        session: "abcd1234/review".into(),
        asked: None,
    });
    downs.push(Down::Uploaded {
        tag: 4,
        session: "abcd1234".into(),
        file: Uploaded {
            id: "b".repeat(64),
            name: "shot.png".into(),
            kind: UploadedKind::Media,
            bytes: 1024,
        },
    });
    downs.push(Down::DraftConflict {
        session: "abcd1234".into(),
        text: "mine".into(),
        caret: 4,
        revision: 7,
    });
    downs.push(Down::Models {
        tag: 7,
        models: vec!["big".into(), "small".into()],
    });

    let written: Vec<Value> = downs.iter().map(written).collect();

    assert_eq!(
        written[4],
        json!({"type": "page", "tag": 2, "session": "abcd1234", "from": 9, "records": [started]})
    );
    assert_eq!(
        written[6],
        json!({"type": "event", "session": "abcd1234",
               "event": {"type": "record", "data": {"seq": 9, "record": started}}})
    );
    assert_eq!(
        written[8]["event"],
        json!({"type": "live", "data": {"type": "delta", "data": {"type": "text", "text": "hi"}}})
    );
    assert_eq!(
        written[9]["event"],
        json!({"type": "live", "data": {"type": "delta", "data": {"type": "call", "text": "shell"}}})
    );

    // A save written from another draft is answered with the one held,
    // which is a message of its own and not a failure.
    assert_eq!(
        written[written.len() - 2],
        json!({"type": "draft_conflict", "session": "abcd1234", "text": "mine",
               "caret": 4, "revision": 7})
    );
    assert_eq!(
        written[written.len() - 1],
        json!({"type": "models", "tag": 7, "models": ["big", "small"]})
    );

    // Unnamed call delta (`Delta::Call(None)`) also round-trips cleanly on the wire.
    let unnamed = Down::Event {
        session: "abcd1234".into(),
        event: Event::Live(Live::Delta(Delta::Call(None))),
    };
    let encoded = serde_json::to_value(&unnamed).unwrap();
    assert_eq!(
        encoded["event"],
        json!({"type": "live", "data": {"type": "delta", "data": {"type": "call", "text": null}}})
    );
    assert!(matches!(
        serde_json::from_value::<Down>(encoded).unwrap(),
        Down::Event {
            session,
            event: Event::Live(Live::Delta(Delta::Call(None))),
        } if session == "abcd1234"
    ));
    assert_eq!(
        written[10]["event"],
        json!({"type": "live", "data": {"type": "dropped"}})
    );
    assert_eq!(
        written[11]["event"],
        json!({"type": "live", "data": {"type": "asked", "data": {"call": "call-1", "why": "rm"}}})
    );
    assert_eq!(
        written[12]["event"],
        json!({"type": "status", "data": {"status": null, "runtime": {"can_continue": false, "can_compact": false, "defers_settings": false, "pending_settings": false}}})
    );
    assert_eq!(
        written[14]["event"],
        json!({"type": "fault", "data": {"code": "IoError", "summary": "IoError"}})
    );
    assert_eq!(
        written[16],
        json!({"type": "profiles", "tag": 3, "profiles": [
            {
                "name": "sol",
                "efforts": ["low", "high"],
                "effort": "high",
                "context_tokens": 200000,
                "shells": ["shell", "box"],
                "moving_shells": ["box"],
            },
            {"name": "luna"},
        ]})
    );
    assert_eq!(written[17], json!({"type": "done", "tag": 4}));
    assert_eq!(
        written[18],
        json!({"type": "loadable", "tag": 5, "files": [
            {"name": "skill/review/SKILL.md", "about": "How a change is reviewed."}
        ]})
    );
    assert_eq!(
        written[19],
        json!({"type": "recall", "tag": 6, "prompts": [
            {"text": "go on"},
            {"text": "fix the\nlogin", "unsent": true}
        ]})
    );
    assert_eq!(
        written[20],
        json!({"type": "deleted", "sessions": ["abcd1234", "abcd1234/review"]})
    );
    assert_eq!(
        written[23],
        json!({"type": "uploaded", "tag": 4, "session": "abcd1234",
               "file": {"id": "b".repeat(64), "name": "shot.png", "kind": "media", "bytes": 1024}})
    );
}

#[test]
fn a_live_question_keeps_its_frozen_loads() {
    let loads = vec![
        serde_json::from_value(json!({
            "slot": "stdin", "name": "notes",
            "value": {"id": "ab".repeat(32), "kind": "bytes", "bytes": 1}
        }))
        .unwrap(),
    ];
    let mut mirror = lh_client::mirror::Mirror::new("s").paged(4);
    mirror.apply(
        Event::Head {
            next: 0,
            glance: Box::default(),
            status: None,
            runtime: Runtime::default(),
            catchup: Vec::new(),
        },
        None,
        0,
        0,
    );
    mirror.apply(
        Event::Live(Live::Asked {
            call: "c".into(),
            why: "ask".into(),
            loads: loads.clone(),
        }),
        None,
        0,
        0,
    );

    assert_eq!(mirror.question.unwrap().loads, loads);
}

#[test]
fn wire_error_bounds_code_summary_and_detail_on_utf8_boundaries() {
    use lh_client::protocol::{
        ERROR_CODE_LIMIT, ERROR_DETAIL_LIMIT, ERROR_SUMMARY_LIMIT, WireError,
    };
    use lh_core::error::{Error, Fact};

    // Simple error has no redundant detail.
    let simple = WireError::from(&Error::new("SessionBusy"));
    assert_eq!(simple.code, "SessionBusy");
    assert_eq!(simple.summary, "SessionBusy");
    assert_eq!(simple.detail, None);
    assert_eq!(simple.display_detail(), "SessionBusy");

    // Error with facts keeps single-line summary and multi-line detail.
    let rich = Error::new("FileNotFound")
        .with(Fact::Path("~/config.yaml".into()))
        .with(Fact::Reason("line one\nline two".into()));
    let wire = WireError::from(&rich);
    assert_eq!(wire.code, "FileNotFound");
    assert!(!wire.summary.contains('\n'));
    assert!(wire.summary.contains("~/config.yaml"));
    assert!(wire.detail.as_deref().is_some_and(|d| d.contains('\n')));

    // Oversized UTF-8 strings truncate cleanly on char boundaries.
    let huge = "🦀".repeat(5000);
    let bounded = WireError::new(&huge, format!("{huge}\nsecond"), Some(&huge));
    assert!(bounded.code.len() <= ERROR_CODE_LIMIT);
    assert!(bounded.summary.len() <= ERROR_SUMMARY_LIMIT);
    assert!(!bounded.summary.contains('\n'));
    assert!(
        bounded
            .detail
            .as_deref()
            .is_some_and(|d| d.len() <= ERROR_DETAIL_LIMIT)
    );
}

#[test]
fn mirror_catchup_preserves_usage_glance_and_history_and_resets_on_gap() {
    use super::common::*;
    use lh_client::{
        mirror::{Mirror, WantStep},
        protocol::Up,
        record::Record,
    };
    use lh_core::usage::Usage;
    use std::sync::Arc;

    let mut session = Session::new(auto());
    let mut first = answer("first");
    first.usage =
        Some(Usage::parse(&json!({"prompt_tokens": 100, "completion_tokens": 50})).unwrap());
    session.prompt("one");
    session.reply(first);
    let after_turn_one = session.log.len();

    let mut second = answer("second");
    second.usage =
        Some(Usage::parse(&json!({"prompt_tokens": 200, "completion_tokens": 80})).unwrap());
    session.prompt("two");
    session.reply(second);
    let log: Vec<Arc<Record>> = session.log.into_iter().map(Arc::new).collect();

    // Initial subscribe at after_turn_one, then page back to 0.
    let mut mirror = Mirror::new("s").paged(128);
    let mut tag = 0;
    let subscribe = |after| {
        WantStep::Send(Up::Subscribe {
            session: "s".into(),
            after,
        })
    };
    assert_eq!(mirror.want(&mut tag, false), subscribe(None));

    let glance_first = Glance::of(log[..after_turn_one].iter().map(Arc::as_ref));
    mirror.apply(
        Event::Head {
            next: after_turn_one as u64,
            glance: Box::new(glance_first),
            status: None,
            runtime: Runtime::default(),
            catchup: vec![],
        },
        None,
        0,
        0,
    );
    let read = |before: usize, limit: usize, tag| {
        WantStep::Send(Up::Read {
            tag,
            session: "s".into(),
            before: before as u64,
            limit,
        })
    };
    let want = mirror.want(&mut tag, false);
    assert_eq!(want, read(after_turn_one, after_turn_one, 1));
    mirror.page(1, 0, log[..after_turn_one].to_vec(), None, 0);
    assert_eq!(mirror.want(&mut tag, false), WantStep::Idle);
    assert_eq!(mirror.glance.turns, 1);
    assert!(!mirror.history().nodes().is_empty());
    assert_eq!(mirror.glance.usage.prompt, 100);
    assert_eq!(mirror.glance.usage.completion, 50);

    // Disconnect and reconnect with bounded catchup carrying turn 2.
    mirror.lose();
    let want = mirror.want(&mut tag, false);
    assert_eq!(want, subscribe(Some(after_turn_one as u64)));

    let glance_full = Glance::of(log.iter().map(Arc::as_ref));
    mirror.apply(
        Event::Head {
            next: log.len() as u64,
            glance: Box::new(glance_full.clone()),
            status: None,
            runtime: Runtime::default(),
            catchup: log[after_turn_one..].to_vec(),
        },
        None,
        0,
        0,
    );

    // No extra Read needed, exact usage (no double-count), both turns present.
    assert_eq!(mirror.want(&mut tag, false), WantStep::Idle);
    assert_eq!(mirror.glance.usage.prompt, 300);
    assert_eq!(mirror.glance.usage.completion, 130);
    assert_eq!(mirror.glance, glance_full);
    assert_eq!(mirror.glance.turns, 2);
    assert_eq!(mirror.history().nodes().len(), 2);
    assert_eq!(mirror.history().next(), log.len() as u64);

    // Disconnect again with a gap exceeding catchup budget (empty catchup, head advanced):
    // Mirror resets records and requests a fresh backward page.
    mirror.lose();
    mirror.apply(
        Event::Head {
            next: log.len() as u64 + 50,
            glance: Box::new(glance_full),
            status: None,
            runtime: Runtime::default(),
            catchup: vec![],
        },
        None,
        0,
        0,
    );
    assert!(mirror.history().nodes().is_empty());
    let want = mirror.want(&mut tag, false);
    assert_eq!(want, read(log.len() + 50, (log.len() + 50).min(128), 2));
}

#[test]
fn the_glance_carries_the_cache_outcome_and_an_old_head_reads_without_it() {
    use lh_client::protocol::CacheOutcome;

    let glance = |outcome: Option<CacheOutcome>| Glance {
        profile: "dev".into(),
        model: "m".into(),
        cache_outcome: outcome,
        ..Glance::default()
    };
    let outcome =
        |outcome: Option<CacheOutcome>| written(&glance(outcome))["cache_outcome"].clone();

    for (found, said) in [
        (CacheOutcome::Hit, json!({"what": "hit"})),
        (CacheOutcome::Wrote, json!({"what": "wrote"})),
        (CacheOutcome::Rebuilt, json!({"what": "rebuilt"})),
        (CacheOutcome::Lapsed, json!({"what": "lapsed"})),
        (CacheOutcome::Unexplained, json!({"what": "unexplained"})),
        (CacheOutcome::Unknown, json!({"what": "unknown"})),
    ] {
        assert_eq!(outcome(Some(found)), said);
    }

    // Nothing found is nothing said: the field is left out, and a head written
    // before it existed reads as one with nothing to say.
    assert_eq!(outcome(None), Value::Null);

    let mut old = to_value(glance(None)).unwrap();
    let removed = old.as_object_mut().unwrap().remove("cache_outcome");
    assert!(removed.is_none());

    let read: Glance = from_value(old.clone()).unwrap();
    assert!(read.cache_outcome.is_none());
    assert_eq!(to_value(&read).unwrap(), old);
}

#[test]
fn pending_glance_and_hello_config_round_trip_cleanly() {
    use lh_client::protocol::PendingGlance;
    use lh_core::argv::{Argv, InputMode, Shell};
    use std::collections::BTreeMap;

    assert_eq!(VERSION, 42);

    // Down::Hello omits config when None and carries it when Some.
    let hello_none = Down::Hello {
        version: VERSION,
        config: None,
    };
    assert_eq!(
        written(&hello_none),
        json!({"type": "hello", "version": 42})
    );

    let hello_some = Down::Hello {
        version: VERSION,
        config: Some("/etc/lh/config.yaml".into()),
    };
    assert_eq!(
        written(&hello_some),
        json!({"type": "hello", "version": 42, "config": "/etc/lh/config.yaml"})
    );

    // PendingGlance::effort preserves all three states: None, Some(None), Some(Some(e)).
    let none_effort = PendingGlance::default();
    assert!(none_effort.is_empty());
    let cleared_effort = PendingGlance {
        effort: Some(None),
        ..PendingGlance::default()
    };
    assert!(!cleared_effort.is_empty());
    let cleared_json = written(&cleared_effort);
    assert_eq!(cleared_json, json!({"effort": null}));
    let cleared_back: PendingGlance = from_value(cleared_json).unwrap();
    assert_eq!(cleared_back.effort, Some(None));

    let full = PendingGlance {
        profile: Some("review".into()),
        effort: Some(Some(Effort::High)),
        shells: Some(vec![Shell {
            name: "shell".into(),
            launcher: Argv::try_from(vec!["bash".into(), "-c".into()]).unwrap(),
            cwd: None,
            input: InputMode::Arg,
            env: BTreeMap::new(),
        }]),
        switches: vec![Switch {
            tool: Builtin::Mcp,
            name: "jira".into(),
            on: false,
        }],
        agent_model: Some("fast".into()),
        agent_effort: Some(Some(Effort::Low)),
        agent_max: Some(None),
        compact: true,
    };
    assert!(!full.is_empty());
    let back: PendingGlance = from_value(written(&full)).unwrap();
    assert_eq!(back, full);

    // Runtime omits empty pending and carries non-empty pending.
    let empty_rt = Runtime::default();
    assert!(to_value(&empty_rt).unwrap().get("pending").is_none());
    let active_rt = Runtime {
        pending: full,
        ..Runtime::default()
    };
    assert!(to_value(&active_rt).unwrap().get("pending").is_some());
    let rt_back: Runtime = from_value(written(&active_rt)).unwrap();
    assert_eq!(rt_back, active_rt);
}

#[test]
fn stream_tracks_bounded_call_names_replays_and_clears_on_edit() {
    use lh_client::{
        protocol::{STREAM_CALL_NAME_LIMIT, STREAM_CALLS_LIMIT, Stream},
        record::{Edit, EditKind, Entry, Source},
    };

    let mut stream = Stream::default();
    assert!(stream.is_empty());

    // Unnamed call sets calling=true and replays as Delta::Call(None).
    stream.live(&Live::Delta(Delta::Call(None)));
    assert!(!stream.is_empty());
    assert!(stream.calling);
    assert!(stream.calls.is_empty());
    assert_eq!(stream.events(), [Live::Delta(Delta::Call(None))]);

    // Named calls append in order, truncating names and bounding count.
    let long_name = "🦀".repeat(STREAM_CALL_NAME_LIMIT);
    stream.live(&Live::Delta(Delta::Call(Some("shell".into()))));
    stream.live(&Live::Delta(Delta::Call(Some(long_name))));
    for i in 0..STREAM_CALLS_LIMIT + 5 {
        stream.live(&Live::Delta(Delta::Call(Some(format!("tool-{i}")))));
    }
    assert_eq!(stream.calls.len(), STREAM_CALLS_LIMIT);
    assert_eq!(stream.calls[0], "shell");
    assert!(stream.calls[1].len() <= STREAM_CALL_NAME_LIMIT);

    // Replay into a fresh Stream matches exactly.
    let mut replayed = Stream::default();
    for event in stream.events() {
        replayed.live(&event);
    }
    assert_eq!(replayed, stream);

    // Record::Edit clears the stream (e.g. after compaction edit).
    stream.record(&Record::Edit(Edit {
        kind: EditKind::Compaction,
        entries: vec![Entry::Keep(Source::record(1))],
        frame: None,
    }));
    assert!(stream.is_empty());
    assert!(stream.calls.is_empty());
    assert!(!stream.calling);
}
