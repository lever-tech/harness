//! What goes over a connection reads back as it was sent, in a form that
//! is written down here so that it does not change by accident.
use lh_core::{
    model::Effort,
    policy::Approval,
    record::Switch,
    status::{Phase, Status},
    usage::UsageTotal,
};
use lh_session::{
    machine::{Delta, Live},
    protocol::{Down, Event, Glance, Launch, Loadable, Up, VERSION},
    record::{Outcome, Record},
    roster::{Brief, Ended},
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
        },
        Up::Subscribe { session: session() },
        Up::Leave { session: session() },
        Up::Read {
            tag: 2,
            session: session(),
            from: 40,
            limit: 64,
        },
        Up::Prompt {
            session: session(),
            key: 3,
            text: "hi".into(),
            load: Vec::new(),
        },
        Up::Withdraw {
            session: session(),
            inputs: vec![4, 5],
        },
        Up::Stop { session: session() },
        Up::Answer {
            session: session(),
            call: "call-1".into(),
            approval: Approval::AllowOnce,
            note: None,
        },
        Up::Compact {
            session: session(),
            key: 6,
            focus: None,
        },
        Up::Seen {
            session: session(),
            seq: 77,
        },
        Up::Rewind {
            session: session(),
            key: 8,
            to: 40,
        },
        Up::Set {
            session: session(),
            key: 9,
            name: Some(String::new()),
            effort: Some(Effort::Default),
            profile: None,
            shell: None,
            switch: None,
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
            key: 13,
        },
        Up::Set {
            session: session(),
            key: 14,
            name: None,
            effort: None,
            profile: Some("review".into()),
            shell: Some(Launch {
                name: "shell".into(),
                words: vec!["/srv/a b".into()],
            }),
            switch: None,
        },
        Up::Prompt {
            session: session(),
            key: 15,
            text: "as @skill/review/SKILL.md says".into(),
            load: vec!["skill/review/SKILL.md".into()],
        },
        Up::Loadable {
            tag: 16,
            profile: "review".into(),
        },
        Up::Recall,
        Up::Did {
            session: session(),
            what: "zoom".into(),
        },
        Up::Set {
            session: session(),
            key: 17,
            name: None,
            effort: None,
            profile: None,
            shell: None,
            switch: Some(Switch {
                tool: "mcp".into(),
                name: "github".into(),
                on: false,
            }),
        },
        Up::Fork {
            tag: 18,
            session: session(),
        },
        Up::Delete {
            tag: 19,
            session: "abcd1234".into(),
        },
        Up::Warm {
            tag: 20,
            session: session(),
        },
    ];

    for up in &ups {
        let back: Up = from_value(written(up)).unwrap();
        assert_eq!(&back, up);
    }

    assert_eq!(to_value(&ups[1]).unwrap(), json!({"type": "watch"}));
    assert_eq!(
        to_value(&ups[6]).unwrap(),
        json!({"type": "prompt", "session": "abcd1234/review", "key": 3, "text": "hi"})
    );
    assert_eq!(
        to_value(&ups[9]).unwrap(),
        json!({"type": "answer", "session": "abcd1234/review", "call": "call-1",
               "approval": "allow_once", "note": null})
    );
    assert_eq!(
        to_value(&ups[13]).unwrap(),
        json!({"type": "set", "session": "abcd1234/review", "key": 9, "name": "",
               "effort": "default", "profile": null, "shell": null, "switch": null})
    );
    assert_eq!(
        to_value(&ups[18]).unwrap(),
        json!({"type": "set", "session": "abcd1234/review", "key": 14, "name": null,
               "effort": null, "profile": "review",
               "shell": {"name": "shell", "words": ["/srv/a b"]}, "switch": null})
    );
    assert_eq!(
        to_value(&ups[23]).unwrap(),
        json!({"type": "set", "session": "abcd1234/review", "key": 17, "name": null,
               "effort": null, "profile": null, "shell": null,
               "switch": {"tool": "mcp", "name": "github", "on": false}})
    );

    assert_eq!(
        to_value(&ups[19]).unwrap(),
        json!({"type": "prompt", "session": "abcd1234/review", "key": 15,
               "text": "as @skill/review/SKILL.md says", "load": ["skill/review/SKILL.md"]})
    );
    assert_eq!(
        to_value(&ups[25]).unwrap(),
        json!({"type": "delete", "tag": 19, "session": "abcd1234"})
    );
    assert_eq!(
        to_value(&ups[26]).unwrap(),
        json!({"type": "warm", "tag": 20, "session": "abcd1234/review"})
    );
    assert_eq!(
        to_value(&ups[20]).unwrap(),
        json!({"type": "loadable", "tag": 16, "profile": "review"})
    );
    assert_eq!(to_value(&ups[21]).unwrap(), json!({"type": "recall"}));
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

    // What a client leaves out is absent.
    let brief = [
        json!({"type": "answer", "session": "a", "call": "c", "approval": "deny"}),
        json!({"type": "set", "session": "a", "key": 1, "effort": "high"}),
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
    };
    assert_eq!(bare, expected);
}

#[test]
fn every_message_down_reads_back_as_it_was() {
    let started = json!({"type": "started", "turn": 1, "at_ms": 2});
    let record: Arc<Record> = Arc::new(from_value(started.clone()).unwrap());

    let status = Status {
        run: 1,
        phase: Phase::Thinking,
        phase_elapsed_ms: 10,
        turn_started_unix_ms: 1_700_000_000_000,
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
        },
        Event::Record {
            seq: 9,
            record: record.clone(),
        },
        Event::Live(Live::Delta(Delta::Reasoning("hm".into()))),
        Event::Live(Live::Delta(Delta::Text("hi".into()))),
        Event::Live(Live::Delta(Delta::Call)),
        Event::Live(Live::Dropped),
        Event::Live(Live::Asked {
            call: "call-1".into(),
            why: "rm".into(),
            loads: Vec::new(),
        }),
        Event::Status(None),
        Event::Status(Some(status)),
        Event::Refused {
            client: "00000000000000aa".into(),
            key: 3,
            error: "QueueFull".into(),
        },
        Event::Fault("IoError".into()),
    ];

    let brief = Brief {
        id: "abcd1234".into(),
        saved: true,
        name: Some("fix".into()),
        profile: "default".into(),
        model: "m".into(),
        turns: 2,
        usage: UsageTotal::default(),
        context_tokens: Some(200_000),
        context_used: Some(42_000),
        active_ms: 5,
        phase: None,
        call: None,
        ended: Some(Ended {
            seq: 30,
            outcome: Outcome::Completed,
            error: None,
            said: Some("The parser reads".into()),
        }),
        seen: None,
        fault: None,
    };

    let mut downs = vec![
        Down::Hello { version: VERSION },
        Down::Briefs {
            briefs: vec![brief],
        },
        Down::Created {
            tag: 1,
            session: "abcd1234".into(),
        },
        Down::Failed {
            tag: 2,
            error: "UnknownSession".into(),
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
        profiles: vec!["sol".into(), "luna".into()],
    });
    downs.push(Down::Gone {
        sessions: vec!["abcd1234".into(), "abcd1234/review".into()],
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
        prompts: vec!["go on".into(), "fix the\nlogin".into()],
    });
    downs.push(Down::Event {
        session: "abcd1234".into(),
        event: Event::Taken {
            client: "00000000000000aa".into(),
            key: 4,
        },
    });
    downs.push(Down::Deleted {
        sessions: vec!["abcd1234".into(), "abcd1234/review".into()],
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
        json!({"type": "live", "data": {"type": "delta", "data": {"type": "call"}}})
    );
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
        json!({"type": "status", "data": null})
    );
    assert_eq!(
        written[15]["event"],
        json!({"type": "fault", "data": "IoError"})
    );
    assert_eq!(
        written[16],
        json!({"type": "profiles", "tag": 3, "profiles": ["sol", "luna"]})
    );
    assert_eq!(
        written[17],
        json!({"type": "gone", "sessions": ["abcd1234", "abcd1234/review"]})
    );
    assert_eq!(written[18], json!({"type": "done", "tag": 4}));
    assert_eq!(
        written[19],
        json!({"type": "loadable", "tag": 5, "files": [
            {"name": "skill/review/SKILL.md", "about": "How a change is reviewed."}
        ]})
    );
    assert_eq!(
        written[20],
        json!({"type": "recall", "prompts": ["go on", "fix the\nlogin"]})
    );
    assert_eq!(
        written[21]["event"],
        json!({"type": "taken", "data": {"client": "00000000000000aa", "key": 4}})
    );
    assert_eq!(
        written[22],
        json!({"type": "deleted", "sessions": ["abcd1234", "abcd1234/review"]})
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
    let mut mirror = lh_session::protocol::Mirror::new(4);
    mirror.apply(Event::Head {
        next: 0,
        glance: Box::default(),
        status: None,
    });
    mirror.apply(Event::Live(Live::Asked {
        call: "c".into(),
        why: "ask".into(),
        loads: loads.clone(),
    }));

    assert_eq!(mirror.question.unwrap().loads, loads);
}
