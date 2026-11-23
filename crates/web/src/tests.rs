//! Fixtures: one page and one owner, with no socket, no clock and no
//! provider.
//!
//! The page is driven as a browser drives it — a room, the bytes, the take,
//! the answer's length and JSON — and the owner is driven as the stream
//! delivers it: whole lines of the protocol, built by the protocol's own
//! types, so that a fixture cannot drift from what `lh serve` writes.
use crate::abi::{Engine, ROOM_MOST};
use lh_core::{
    status::{Phase, Status},
    usage::UsageTotal,
    value::{Id, Kind as ValueKind, Load, Ref},
};
use lh_session::{
    machine::Live,
    protocol::{Down, Event, Glance, VERSION},
    record::{Accepted, Record, Seq},
    roster::Brief,
};
use serde_json::{Value, json};
use std::sync::Arc;

/// The name this page has, for the life of the document.
const CLIENT: &str = "0123456789abcdef";
/// The session the fixtures follow.
const SESSION: &str = "root01";

/// A page, driven through the room and the take as a browser is.
struct Page {
    engine: Engine,
}

impl Page {
    fn new() -> Self {
        Self {
            engine: Engine::new(),
        }
    }

    /// One framed input, written into the room and taken: the answer's JSON.
    fn exchange(&mut self, framed: &[u8]) -> Option<Value> {
        let len = u32::try_from(framed.len()).expect("a length");
        let room = self.engine.room(len)?;
        room.copy_from_slice(framed);

        let answer = self.engine.take(len)?;
        let size = u32::from_le_bytes(answer[..4].try_into().expect("four bytes"));

        assert_eq!(
            usize::try_from(size).expect("a size"),
            answer.len() - 4,
            "the length is the answer's"
        );

        serde_json::from_slice(&answer[4..]).ok()
    }

    /// One action of the page's.
    fn act(&mut self, action: Value) -> Value {
        let mut framed = b"!".to_vec();
        framed.extend_from_slice(action.to_string().as_bytes());

        self.exchange(&framed).expect("an action is taken")
    }

    /// One line of the owner's.
    fn down(&mut self, down: &Down) -> Value {
        let mut framed = b"+".to_vec();
        framed.extend_from_slice(serde_json::to_string(down).expect("a line").as_bytes());

        self.exchange(&framed).expect("a line is taken")
    }
}

/// The lines one answer carries, as values.
fn lines(answer: &Value) -> Vec<Value> {
    let up = answer["up"].as_array().expect("lines of the owner's");

    up.iter()
        .map(|line| serde_json::from_str(line.as_str().expect("a line")).expect("JSON"))
        .collect()
}

/// The lines one answer carries of one kind.
fn sent(answer: &Value, kind: &str) -> Vec<Value> {
    lines(answer)
        .into_iter()
        .filter(|line| line["type"] == kind)
        .collect()
}

/// The blocks of one answer.
fn blocks(answer: &Value) -> Vec<Value> {
    answer["state"]["blocks"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn brief(id: &str) -> Brief {
    Brief {
        id: id.into(),
        saved: true,
        name: None,
        profile: "default".into(),
        model: "m".into(),
        turns: 0,
        usage: UsageTotal::default(),
        context_tokens: None,
        context_used: None,
        active_ms: 0,
        phase: None,
        call: None,
        ended: None,
        seen: None,
        fault: None,
    }
}

fn hello() -> Down {
    Down::Hello { version: VERSION }
}

fn briefs(list: Vec<Brief>) -> Down {
    Down::Briefs { briefs: list }
}

fn head_of(session: &str, next: Seq) -> Down {
    let glance = Box::new(Glance::default());

    Down::Event {
        session: session.into(),
        event: Event::Head {
            next,
            glance,
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    }
}

fn record(seq: Seq, record: Record) -> Down {
    Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq,
            record: Arc::new(record),
        },
    }
}

fn page_of(session: &str, tag: u64, from: Seq, records: Vec<Record>) -> Down {
    Down::Page {
        tag,
        session: session.into(),
        from,
        records: records.into_iter().map(Arc::new).collect(),
    }
}

fn status(phase: Phase) -> Down {
    let status = Status {
        run: 0,
        phase,
        phase_elapsed_ms: 0,
        turn_started_unix_ms: 0,
        turn_elapsed_ms: 0,
        attempt: 0,
        retry: None,
        call: None,
    };

    Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: Some(status),
            runtime: Default::default(),
        },
    }
}

/// The owner asks whether `call` may run.
fn asked(call: &str) -> Down {
    let load = Load {
        slot: "stdin".into(),
        name: "README.md".into(),
        value: Ref {
            id: Id::of(&[7; 32]),
            kind: ValueKind::Bytes,
            bytes: 42,
            media: Some("text/markdown".into()),
            partial: false,
            lines: Some(3),
        },
    };
    let live = Live::Asked {
        call: call.into(),
        why: "the rule asks".into(),
        loads: vec![load],
    };

    Down::Event {
        session: SESSION.into(),
        event: Event::Live(live),
    }
}

fn record_of(value: Value) -> Record {
    serde_json::from_value(value).expect("a record of the log")
}

/// The session's first record, which every window of a log begins with.
fn session_header() -> Record {
    record_of(json!({
        "type": "session",
        "version": 30,
        "shells": [],
        "directory": "/tmp",
        "created_ms": 0,
    }))
}

fn started(turn: u64) -> Record {
    record_of(json!({"type": "started", "turn": turn, "at_ms": 0}))
}

fn done(turn: u64) -> Record {
    record_of(json!({
        "type": "done",
        "turn": turn,
        "outcome": "completed",
        "timing": {"total_ms": 10, "ended_unix_ms": 20, "by_phase": {}},
    }))
}

fn ended(turn: u64, outcome: &str) -> Record {
    record_of(json!({
        "type": "done",
        "turn": turn,
        "outcome": outcome,
        "timing": {"total_ms": 10, "ended_unix_ms": 20, "by_phase": {}},
    }))
}

fn said(text: &str) -> Record {
    record_of(json!({
        "type": "message",
        "message": {"role": "assistant", "content": text},
    }))
}

fn called(id: &str) -> Record {
    record_of(json!({
        "type": "message",
        "message": {
            "role": "assistant",
            "tool_calls": [{
                "id": id,
                "type": "function",
                "function": {"name": "shell", "arguments": "{\"command\":\"ls -la\"}"},
            }],
        },
    }))
}

fn input(client: &str, key: u64, text: &str) -> Record {
    record_of(json!({
        "type": "input",
        "id": key,
        "client": client,
        "key": key,
        "text": text,
        "at_ms": 0,
    }))
}

fn accepted(client: &str, key: u64, text: &str) -> Accepted {
    Accepted {
        id: key,
        client: client.into(),
        key,
        text: text.into(),
        own: None,
        files: Vec::new(),
        at_ms: 0,
        origin: Default::default(),
    }
}

/// A page that has greeted the owner and has the list.
fn reach_online(page: &mut Page) {
    reach_online_among(page, &[]);
}

/// The same, with other sessions in the list besides [`SESSION`].
fn reach_online_among(page: &mut Page, others: &[&str]) {
    let mut list = vec![brief(SESSION)];

    list.extend(others.iter().map(|id| brief(id)));
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(list));
}

/// A page that follows [`SESSION`], with the log's first record read back:
/// the window begins the log, so nothing is asked for unasked.
fn reach_selected(page: &mut Page) {
    reach_selected_among(page, &[]);
}

/// The same, with other sessions in the list the page may choose instead.
fn reach_selected_among(page: &mut Page, others: &[&str]) {
    reach_online_among(page, others);
    page.act(json!({"type": "select", "session": SESSION}));

    let answer = page.down(&head_of(SESSION, 1));
    let read = sent(&answer, "read").pop().expect("a page of the log");
    let tag = read["tag"].as_u64().expect("a tag");
    let before = read["before"].as_u64().expect("a before");
    let limit = read["limit"].as_u64().expect("a limit");
    let from = before.saturating_sub(limit);

    let answer = page.down(&page_of(SESSION, tag, from, vec![session_header()]));
    assert_eq!(sent(&answer, "read").len(), 0, "the window begins the log");
    assert_eq!(answer["state"]["ready"], json!(true));
}

#[test]
fn only_an_accepted_record_names_the_successors_of_live_blocks() {
    use lh_session::machine::Delta;

    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));
    let live = |delta| Down::Event {
        session: SESSION.into(),
        event: Event::Live(Live::Delta(delta)),
    };
    let reply = || {
        record_of(json!({
            "type": "message",
            "message": {"role": "assistant", "reasoning": "Thought", "content": "Answer"},
        }))
    };
    page.down(&live(Delta::Reasoning("Thought".into())));
    page.down(&live(Delta::Text("Answer".into())));
    page.down(&live(Delta::Call));
    let answer = page.down(&record(2, reply()));
    assert_eq!(
        answer["recorded"],
        json!([["thinking", "2:thought"], ["saying", "2:text"]])
    );
    let ids: Vec<_> = blocks(&answer)
        .into_iter()
        .map(|block| block["id"].clone())
        .collect();
    assert!(ids.contains(&json!("2:thought")) && ids.contains(&json!("2:text")));

    // The next reply didn't stream reasoning, and a gap can't name a successor.
    page.down(&live(Delta::Text("Answer".into())));
    let answer = page.down(&record(3, reply()));
    assert_eq!(answer["recorded"], json!([["saying", "3:text"]]));
    page.down(&live(Delta::Text("Answer".into())));
    assert!(page.down(&record(5, reply())).get("recorded").is_none());
}

#[test]
fn a_page_is_online_only_once_the_owner_greeted_it_and_sent_the_list() {
    let mut page = Page::new();
    let answer = page.act(json!({"type": "connect", "client": CLIENT}));

    assert_eq!(answer["state"]["connection"], "connecting");
    assert_eq!(answer["reconnect"], json!(false));

    let greeting = sent(&answer, "hello");
    assert_eq!(greeting.len(), 1);
    assert_eq!(greeting[0]["client"], CLIENT);
    assert_eq!(greeting[0]["version"], VERSION);
    assert_eq!(greeting[0]["attended"], json!(true));
    assert_eq!(greeting[0]["build"], "");
    assert_eq!(
        sent(&answer, "watch").len(),
        0,
        "the list waits for a valid greeting"
    );

    let answer = page.down(&hello());
    assert_eq!(sent(&answer, "watch").len(), 1);
    assert_eq!(
        answer["state"]["connection"], "connecting",
        "a greeting alone is nothing"
    );

    let answer = page.down(&briefs(vec![brief(SESSION)]));
    assert_eq!(answer["state"]["connection"], "online");
    assert_eq!(answer["state"]["sessions"][0]["id"], SESSION);
    assert_eq!(answer["state"]["sessions"][0]["attention"], "idle");
    assert_eq!(answer["state"]["sessions"][0]["depth"], 0);
}

#[test]
fn a_page_that_speaks_another_version_is_not_sent_anything_more() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));

    let answer = page.down(&Down::Hello {
        version: VERSION + 1,
    });

    assert_eq!(answer["state"]["connection"], "incompatible");
    assert_eq!(
        answer["reconnect"],
        json!(false),
        "a page does not try again"
    );
    assert!(answer["state"]["notice"].as_str().is_some());
}

#[test]
fn a_created_draft_opens_before_it_is_saved_in_the_roster() {
    let mut page = Page::new();
    reach_online(&mut page);

    let answer = page.act(json!({"type": "create", "profile": "default", "directory": ""}));
    let create = sent(&answer, "create");
    assert_eq!(create.len(), 1);
    assert_eq!(create[0]["directory"], "");
    assert_eq!(create[0]["auto"], json!(false));
    assert_eq!(answer["state"]["creating"], json!(true));
    let tag = create[0]["tag"].as_u64().expect("a tag");

    // A second ask while one is being made is not sent.
    let answer = page.act(json!({"type": "create", "profile": "fast", "directory": "/tmp"}));
    assert_eq!(sent(&answer, "create").len(), 0);

    // Created opens the draft immediately; it need not be in the list.
    let answer = page.down(&Down::Created {
        tag,
        session: "made".into(),
    });
    assert_eq!(answer["state"]["selected"], "made");
    assert_eq!(answer["state"]["creating"], json!(false));
    let subscribe = sent(&answer, "subscribe");
    assert_eq!(subscribe.len(), 1);
    assert_eq!(subscribe[0]["session"], "made");
    assert_eq!(answer["state"]["ready"], json!(false));

    let mut draft = brief("made");
    draft.saved = false;
    let answer = page.down(&briefs(vec![draft]));
    assert_eq!(answer["state"]["selected"], "made");
    assert_eq!(answer["state"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(answer["state"]["sessions"][0]["id"], SESSION);
    assert_eq!(
        answer["state"]["known"],
        json!(["made", SESSION]),
        "a draft with no record is no row, and still a session to return to"
    );

    let answer = page.down(&head_of("made", 1));
    assert_eq!(answer["state"]["ready"], json!(true));
}

#[test]
fn a_prompt_is_one_line_under_one_key_and_the_record_that_takes_it_settles_it() {
    let mut page = Page::new();
    reach_selected(&mut page);

    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "hello"}));
    assert_eq!(answer["submitted"], json!(true), "the send took the draft");
    let prompt = sent(&answer, "prompt");
    assert_eq!(prompt.len(), 1);
    assert_eq!(prompt[0]["key"], 1);
    assert_eq!(prompt[0]["text"], "hello");
    assert_eq!(answer["state"]["pending"]["session"], SESSION);
    assert_eq!(
        answer["state"]["pending"]["text"], "",
        "only uncertain text is echoed"
    );
    assert_eq!(answer["state"]["pending"]["uncertain"], json!(false));

    // One prompt of this page is in the air at a time.
    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "again"}));
    assert_eq!(sent(&answer, "prompt").len(), 0);
    assert_eq!(answer["submitted"], json!(false));
    assert!(answer["state"]["notice"].as_str().is_some());

    // The session's own record takes it.
    let answer = page.down(&record(1, input(CLIENT, 1, "hello")));
    assert_eq!(answer["state"]["pending"], Value::Null);
}

#[test]
fn a_loss_before_the_owner_took_the_prompt_keeps_it_and_sends_it_again_under_its_key() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.act(json!({"type": "send", "session": SESSION, "text": "still there?"}));

    let answer = page.act(json!({"type": "lost"}));
    assert_eq!(answer["state"]["connection"], "offline");
    assert_eq!(answer["reconnect"], json!(true), "a page connects again");
    assert_eq!(answer["state"]["pending"]["uncertain"], json!(true));
    assert_eq!(answer["state"]["pending"]["text"], "still there?");

    let answer = page.act(json!({"type": "connect", "client": CLIENT}));
    assert_eq!(sent(&answer, "prompt").len(), 0);

    let answer = page.down(&hello());
    assert_eq!(sent(&answer, "watch").len(), 1);
    let answer = page.down(&briefs(vec![brief(SESSION)]));
    assert_eq!(sent(&answer, "subscribe").len(), 1);
    assert_eq!(sent(&answer, "prompt").len(), 0);

    let answer = page.down(&head_of(SESSION, 1));
    let prompt = sent(&answer, "prompt");
    assert_eq!(prompt.len(), 1, "one prompt for one key");
    assert_eq!(prompt[0]["key"], 1);
    assert_eq!(prompt[0]["text"], "still there?");
    assert_eq!(
        answer["state"]["pending"]["uncertain"], false,
        "nothing was written past it: its own line says what became of it"
    );

    let answer = page.down(&record(1, input(CLIENT, 1, "still there?")));
    assert_eq!(answer["state"]["pending"], Value::Null);
}

#[test]
fn a_loss_after_the_owner_took_the_prompt_replays_nothing() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.act(json!({"type": "send", "session": SESSION, "text": "one"}));
    page.down(&record(1, input(CLIENT, 1, "one")));

    let answer = page.act(json!({"type": "lost"}));
    assert_eq!(answer["state"]["pending"], Value::Null);

    let answer = page.act(json!({"type": "connect", "client": CLIENT}));
    assert_eq!(
        sent(&answer, "prompt").len(),
        0,
        "a prompt the session took is not sent again"
    );
}

#[test]
fn a_prompt_whose_outcome_cannot_be_told_is_kept_and_sent_again_by_hand() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.act(json!({"type": "send", "session": SESSION, "text": "did it land?"}));
    page.act(json!({"type": "lost"}));

    let answer = page.act(json!({"type": "connect", "client": CLIENT}));
    assert_eq!(sent(&answer, "prompt").len(), 0, "wait for the head");

    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    let answer = page.down(&head_of(SESSION, 4));
    assert_eq!(
        answer["state"]["pending"]["uncertain"], true,
        "records were written past where it was sent, and no queue holds it"
    );
    assert_eq!(answer["state"]["pending"]["text"], "did it land?");

    let answer = page.act(json!({"type": "retry_prompt"}));
    let prompt = sent(&answer, "prompt");
    assert_eq!(prompt.len(), 1);
    assert_eq!(prompt[0]["key"], 1, "the same key is taken once");
    assert_eq!(answer["state"]["pending"]["uncertain"], json!(false));
}

#[test]
fn a_head_whose_queue_holds_the_prompt_settles_it() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.act(json!({"type": "send", "session": SESSION, "text": "queued"}));
    page.act(json!({"type": "lost"}));
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));

    let glance = Box::new(Glance {
        queue: vec![accepted(CLIENT, 1, "queued")],
        ..Glance::default()
    });
    let answer = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Head {
            next: 4,
            glance,
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    });

    assert_eq!(
        answer["state"]["pending"],
        Value::Null,
        "the queue holds it"
    );
}

#[test]
fn a_refused_prompt_comes_back_with_its_text_and_is_no_longer_in_the_air() {
    let mut page = Page::new();
    reach_selected(&mut page);
    let sent_answer = page.act(json!({"type": "send", "session": SESSION, "text": "all of it"}));
    let prompt_tag = sent(&sent_answer, "prompt")[0]["tag"].as_u64().unwrap();

    for wrong_tag in [prompt_tag + 1, 999] {
        let answer = page.down(&Down::Failed {
            tag: wrong_tag,
            error: lh_session::protocol::WireError::from(&lh_core::Error::new("NotOurs")),
        });
        assert_eq!(answer["refused"], Value::Null);
        assert_eq!(answer["state"]["pending"]["session"], SESSION);
    }

    let answer = page.down(&Down::Failed {
        tag: prompt_tag,
        error: lh_session::protocol::WireError::from(&lh_core::Error::new("PromptTooLong")),
    });

    assert_eq!(answer["refused"]["session"], SESSION);
    assert_eq!(answer["refused"]["text"], "all of it");
    assert_eq!(answer["state"]["pending"], Value::Null);
    assert!(
        answer["state"]["notice"]
            .as_str()
            .is_some_and(|line| line.starts_with("not sent"))
    );
}

#[test]
fn an_approval_is_answered_once_and_a_control_from_before_is_no_consent() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));
    page.down(&record(2, called("c1")));

    let answer = page.down(&status(Phase::Approval));
    assert_eq!(
        answer["state"]["question"],
        Value::Null,
        "no call is asked about yet"
    );
    assert_eq!(
        answer["state"]["phase"],
        json!({"label": "Approval details unavailable", "active": false})
    );

    let answer = page.down(&asked("unavailable"));
    assert!(answer["state"]["question"].is_null());
    assert_eq!(
        answer["state"]["phase"],
        json!({"label": "Approval details unavailable", "active": false})
    );

    let answer = page.down(&asked("c1"));
    let question = &answer["state"]["question"];
    let token = question["token"].as_str().expect("a token").to_owned();
    assert_eq!(question["tool"], "shell");
    assert_eq!(question["why"], "the rule asks");
    assert_eq!(question["arguments"], "{\"command\":\"ls -la\"}");
    assert_eq!(
        question["loads"].as_str().expect("loads"),
        "stdin ← README.md · 42 bytes · text/markdown · 3 lines"
    );

    // A control drawn before this one, or on another connection, is not it.
    let answer =
        page.act(json!({"type": "answer", "session": SESSION, "token": "0", "allow": true}));
    assert_eq!(sent(&answer, "answer").len(), 0);
    assert!(
        answer["state"]["notice"]
            .as_str()
            .is_some_and(|line| line.contains("out of date"))
    );
    assert!(answer["state"]["question"].is_object(), "it still asks");

    let answer = page.act(json!({
        "type": "answer",
        "session": SESSION,
        "token": token,
        "allow": true,
    }));
    let answered = sent(&answer, "answer");
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0]["call"], "c1");
    assert_eq!(answered[0]["approval"], "allow_once");
    assert_eq!(answer["state"]["question"], Value::Null, "answered once");
    assert_eq!(answer["state"]["phase"], Value::Null);

    // Another connection asks again, and the control from before is stale.
    page.act(json!({"type": "lost"}));
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.down(&head_of(SESSION, 3));
    page.down(&record(3, started(1)));
    page.down(&record(4, called("c1")));
    page.down(&status(Phase::Approval));
    let answer = page.down(&asked("c1"));
    let fresh = answer["state"]["question"]["token"]
        .as_str()
        .expect("a token")
        .to_owned();
    assert_ne!(fresh, token);

    let answer =
        page.act(json!({"type": "answer", "session": SESSION, "token": token, "allow": false}));
    assert_eq!(sent(&answer, "answer").len(), 0);
    let answer =
        page.act(json!({"type": "answer", "session": SESSION, "token": fresh, "allow": false}));
    assert_eq!(sent(&answer, "answer")[0]["approval"], "deny");
}

#[test]
fn a_stop_is_about_the_turn_showing_and_nothing_else() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));

    let answer = page.down(&status(Phase::Thinking));
    assert_eq!(
        answer["state"]["phase"],
        json!({"label": "thinking", "active": true})
    );
    let token = answer["state"]["stop_token"]
        .as_str()
        .expect("a token")
        .to_owned();

    let answer = page.act(json!({"type": "stop", "session": SESSION, "token": "0000000000000000"}));
    assert_eq!(sent(&answer, "stop").len(), 0);
    assert!(answer["state"]["notice"].as_str().is_some());

    let answer = page.act(json!({"type": "stop", "session": SESSION, "token": token}));
    assert_eq!(sent(&answer, "stop").len(), 1);
}

#[test]
fn continue_is_about_the_turn_the_log_ended_last() {
    let mut page = Page::new();
    reach_selected(&mut page);

    let answer = page.down(&record(1, started(1)));
    assert_eq!(answer["state"]["continue_token"], json!(null));

    page.down(&record(2, ended(1, "cancelled")));
    let answer = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: None,
            runtime: lh_session::protocol::Runtime {
                can_continue: true,
                ..Default::default()
            },
        },
    });
    let token = answer["state"]["continue_token"]
        .as_str()
        .expect("a token")
        .to_owned();

    let answer = page.act(json!({
        "type": "continue",
        "session": SESSION,
        "token": "0000000000000000",
    }));
    assert_eq!(sent(&answer, "continue").len(), 0);
    assert!(answer["state"]["notice"].as_str().is_some());

    let answer = page.act(json!({"type": "continue", "session": SESSION, "token": token}));
    assert_eq!(sent(&answer, "continue").len(), 1);
}

#[test]
fn continue_waits_for_the_prompt_in_flight() {
    let mut page = Page::new();
    reach_selected(&mut page);

    page.down(&record(1, started(1)));
    page.down(&record(2, ended(1, "failed")));

    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "again"}));
    assert_eq!(sent(&answer, "prompt").len(), 1);
    assert_eq!(answer["state"]["continue_token"], json!(null));
}

#[test]
fn a_page_for_a_session_no_longer_shown_changes_nothing() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION), brief("other")]));
    page.act(json!({"type": "select", "session": SESSION}));

    let answer = page.down(&head_of(SESSION, 5));
    let read = sent(&answer, "read").pop().expect("a page is asked for");
    let tag = read["tag"].as_u64().expect("a tag");
    let before = read["before"].as_u64().expect("a before");
    let limit = read["limit"].as_u64().expect("a limit");
    let from = before.saturating_sub(limit);
    assert_eq!(before, 5, "the page ends where the window begins");

    // Another session is chosen before the page comes: SESSION stays hot in the LRU.
    let answer = page.act(json!({"type": "select", "session": "other"}));
    assert_eq!(answer["state"]["selected"], "other");
    assert_eq!(sent(&answer, "leave").len(), 0);
    assert_eq!(sent(&answer, "subscribe")[0]["session"], "other");

    let answer = page.down(&page_of(SESSION, tag, from, vec![said("stale")]));
    assert_eq!(
        blocks(&answer).len(),
        0,
        "no block of a session left behind"
    );
    assert_eq!(answer["state"]["ready"], json!(false));
    assert_eq!(sent(&answer, "read").len(), 0);
}

#[test]
fn a_row_that_is_not_in_the_list_is_no_session_to_follow() {
    let mut page = Page::new();
    reach_online(&mut page);

    let answer = page.act(json!({"type": "select", "session": "gone"}));

    assert_eq!(answer["state"]["selected"], Value::Null);
    assert_eq!(sent(&answer, "subscribe").len(), 0);
    assert!(answer["state"]["notice"].as_str().is_some());
}

#[test]
fn a_session_that_leaves_the_list_is_no_longer_shown() {
    let mut page = Page::new();
    reach_selected(&mut page);

    let answer = page.down(&Down::Gone {
        sessions: vec![SESSION.into()],
    });

    assert_eq!(answer["state"]["selected"], Value::Null);
    assert_eq!(answer["state"]["ready"], json!(false));
    assert_eq!(answer["state"]["sessions"], json!([]));
}

#[test]
fn a_deleted_session_takes_its_prompt_back_and_frees_the_page_to_send() {
    let mut page = Page::new();
    reach_selected_among(&mut page, &["other"]);
    page.act(json!({"type": "send", "session": SESSION, "text": "did it land?"}));

    // Another session on screen is not another place for those words.
    let answer = page.act(json!({"type": "select", "session": "other"}));
    assert_eq!(answer["state"]["pending"]["session"], SESSION);
    assert_eq!(answer["state"]["recovered"], Value::Null);

    let answer = page.down(&Down::Deleted {
        sessions: vec![SESSION.into()],
    });

    assert_eq!(sent(&answer, "prompt").len(), 0, "nothing is sent again");
    assert_eq!(answer["state"]["pending"], Value::Null, "no slot is held");
    assert_eq!(answer["state"]["recovered"]["session"], SESSION);
    assert_eq!(answer["state"]["recovered"]["text"], "did it land?");
    assert_eq!(
        answer["state"]["selected"], "other",
        "the session on screen stays"
    );
    assert_eq!(
        answer["state"]["known"],
        json!(["other"]),
        "a session that left the list is none to go back to"
    );
    assert!(
        answer["state"]["notice"]
            .as_str()
            .is_some_and(|line| line.contains("may have arrived")),
        "what is uncertain is said"
    );

    // A session that left the list is none to send that key to.
    let answer = page.act(json!({"type": "retry_prompt"}));
    assert_eq!(sent(&answer, "prompt").len(), 0);

    // The page's one prompt is free for the session on screen.
    let answer = page.down(&head_of("other", 1));
    assert_eq!(answer["state"]["ready"], json!(true));
    let answer = page.act(json!({"type": "send", "session": "other", "text": "this one"}));
    let prompt = sent(&answer, "prompt");
    assert_eq!(prompt.len(), 1);
    assert_eq!(prompt[0]["session"], "other");
    assert_eq!(prompt[0]["key"], 2, "a key is never used twice");
    assert_eq!(
        answer["state"]["recovered"]["text"], "did it land?",
        "the removed session's words stay with the person"
    );
}

#[test]
fn a_prompt_taken_before_its_session_left_is_nothing_to_keep() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.act(json!({"type": "send", "session": SESSION, "text": "taken"}));
    page.down(&record(1, input(CLIENT, 1, "taken")));

    let answer = page.down(&Down::Deleted {
        sessions: vec![SESSION.into()],
    });

    assert_eq!(sent(&answer, "leave")[0]["session"], SESSION);
    assert_eq!(answer["state"]["pending"], Value::Null);
    assert_eq!(
        answer["state"]["recovered"],
        Value::Null,
        "a prompt the session took is no text to keep"
    );
    assert!(
        answer["state"]["notice"]
            .as_str()
            .is_some_and(|line| line.contains("deleted"))
    );
}

#[test]
fn a_watch_snapshot_that_forgets_the_prompt_session_keeps_its_text() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.act(json!({"type": "send", "session": SESSION, "text": "did it land?"}));
    page.act(json!({"type": "lost"}));

    page.act(json!({"type": "connect", "client": CLIENT}));
    let answer = page.down(&hello());
    assert_eq!(sent(&answer, "watch").len(), 1);

    // The first list of a connection is the whole list: SESSION is not in
    // it, so nothing this page will be sent can settle the prompt.
    let answer = page.down(&briefs(vec![brief("other")]));

    assert_eq!(sent(&answer, "prompt").len(), 0, "nothing is sent again");
    assert_eq!(answer["state"]["selected"], Value::Null);
    assert_eq!(answer["state"]["pending"], Value::Null);
    assert_eq!(answer["state"]["recovered"]["session"], SESSION);
    assert_eq!(answer["state"]["recovered"]["text"], "did it land?");

    // The text stays until the person puts it away.
    let answer = page.act(json!({"type": "dismiss_recovered"}));
    assert_eq!(answer["state"]["recovered"], Value::Null);
    assert_eq!(sent(&answer, "prompt").len(), 0);
}

#[test]
fn one_kept_prompt_waits_for_its_slot_and_loses_no_words() {
    let mut page = Page::new();
    reach_selected_among(&mut page, &["second", "third"]);
    page.act(json!({"type": "send", "session": SESSION, "text": "first words"}));
    let answer = page.down(&Down::Gone {
        sessions: vec![SESSION.into()],
    });
    assert_eq!(answer["state"]["recovered"]["text"], "first words");

    // The kept prompt does not hold the page: another session takes its turn.
    page.act(json!({"type": "select", "session": "second"}));
    page.down(&head_of("second", 1));
    let answer = page.act(json!({"type": "send", "session": "second", "text": "second words"}));
    assert_eq!(sent(&answer, "prompt").len(), 1);

    // One kept prompt is what the state carries: this one waits in the air,
    // uncertain, and nothing is written off.
    let answer = page.down(&Down::Deleted {
        sessions: vec!["second".into()],
    });
    assert_eq!(answer["state"]["recovered"]["text"], "first words");
    assert_eq!(answer["state"]["pending"]["session"], "second");
    assert_eq!(answer["state"]["pending"]["text"], "second words");
    assert_eq!(answer["state"]["pending"]["uncertain"], json!(true));

    // So the page sends nothing else while two texts are unresolved ...
    page.act(json!({"type": "select", "session": "third"}));
    page.down(&head_of("third", 1));
    let answer = page.act(json!({"type": "send", "session": "third", "text": "third words"}));
    assert_eq!(sent(&answer, "prompt").len(), 0);

    // ... until the person puts the kept one away: the waiting prompt takes
    // the slot, and its text is still theirs.
    let answer = page.act(json!({"type": "dismiss_recovered"}));
    assert_eq!(answer["state"]["recovered"]["text"], "second words");
    assert_eq!(answer["state"]["pending"], Value::Null);
    assert_eq!(sent(&answer, "prompt").len(), 0);
}

#[test]
fn a_create_the_connection_interrupted_is_not_sent_again() {
    let mut page = Page::new();
    reach_online(&mut page);
    page.act(json!({"type": "create", "profile": "default", "directory": "/tmp/x"}));

    let answer = page.act(json!({"type": "lost"}));
    assert_eq!(answer["state"]["creating"], json!(false));
    assert!(
        answer["state"]["notice"]
            .as_str()
            .is_some_and(|line| line.contains("made")),
        "what is uncertain is said"
    );

    let answer = page.act(json!({"type": "connect", "client": CLIENT}));
    assert_eq!(sent(&answer, "create").len(), 0);
}

#[test]
fn the_profiles_of_the_owner_are_read_when_a_page_asks() {
    let mut page = Page::new();
    reach_online(&mut page);

    let answer = page.act(json!({"type": "profiles"}));
    let ask = sent(&answer, "profiles");
    assert_eq!(ask.len(), 1);
    let tag = ask[0]["tag"].as_u64().expect("a tag");

    let answer = page.down(&Down::Profiles {
        tag,
        profiles: vec!["default".into(), "fast".into()],
    });
    assert_eq!(answer["state"]["profiles"], json!(["default", "fast"]));
}

#[test]
fn the_end_of_a_turn_is_seen_only_after_a_second_in_sight() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));
    page.down(&record(2, said("done")));
    let answer = page.down(&record(3, done(1)));

    assert_eq!(answer["state"]["seen_seq"], "3");
    assert_eq!(answer["state"]["seen_block"], "footer:1:turn");
    assert!(
        blocks(&answer)
            .iter()
            .any(|block| block["id"] == answer["state"]["seen_block"]),
        "the visible footer is the seen target"
    );
    assert_eq!(
        answer["state"]["seen_due"],
        Value::Null,
        "nothing is in sight yet"
    );

    let sight = |session: Value, seq: Value, now: u64| json!({"type": "sight", "session": session, "seq": seq, "now_ms": now});

    let answer = page.act(sight(json!(SESSION), json!("3"), 100));
    assert_eq!(sent(&answer, "seen").len(), 0, "not yet a second");
    assert_eq!(answer["state"]["seen_due"], 1_100);

    let answer = page.act(sight(json!(SESSION), json!("3"), 1_099));
    assert_eq!(sent(&answer, "seen").len(), 0);

    let answer = page.act(sight(json!(SESSION), json!("3"), 1_100));
    let seen = sent(&answer, "seen");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["seq"], 3);
    assert_eq!(answer["state"]["seen_due"], Value::Null);

    let answer = page.act(sight(json!(SESSION), json!("3"), 1_500));
    assert_eq!(
        answer["state"]["seen_due"],
        Value::Null,
        "a seen end never starts another timer"
    );

    let answer = page.act(sight(Value::Null, Value::Null, 2_000));
    assert_eq!(answer["state"]["seen_due"], Value::Null);
    assert_eq!(sent(&answer, "seen").len(), 0);
}

#[test]
fn an_end_that_is_not_shown_is_no_end_to_count_seen() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));
    page.down(&record(2, said("late")));
    page.down(&record(3, done(1)));

    // The page says another end, of another session, or no end at all.
    let answer = page.act(json!({"type": "sight", "session": SESSION, "seq": "2", "now_ms": 10}));
    assert_eq!(answer["state"]["seen_due"], Value::Null);

    let answer = page.act(json!({"type": "sight", "session": "other", "seq": "3", "now_ms": 20}));
    assert_eq!(answer["state"]["seen_due"], Value::Null);

    let answer = page.act(json!({"type": "sight", "session": SESSION, "seq": "3", "now_ms": 30}));
    assert_eq!(answer["state"]["seen_due"], 1_030);
}

#[test]
fn an_earlier_page_can_progress_without_adding_a_complete_turn_yet() {
    let mut page = Page::new();
    reach_selected(&mut page);
    let head = page.down(&head_of(SESSION, 13));
    let read = sent(&head, "read").pop().unwrap();
    let tag = read["tag"].as_u64().unwrap();
    let answer = page.down(&page_of(
        SESSION,
        tag,
        9,
        vec![started(2), said("recent"), said("answer"), done(2)],
    ));
    assert_eq!(answer["state"]["earlier_ready"], true);
    let before = blocks(&answer);

    let earlier = json!({"type": "earlier", "session": SESSION});
    let answer = page.act(earlier.clone());
    let read = sent(&answer, "read").pop().unwrap();
    assert_eq!(read["before"], 9);
    assert_eq!(
        answer["state"]["earlier_ready"], false,
        "the page is in flight"
    );
    let duplicate = page.act(earlier.clone());
    assert!(sent(&duplicate, "read").is_empty());

    let tag = read["tag"].as_u64().unwrap();
    let answer = page.down(&page_of(
        SESSION,
        tag,
        5,
        vec![
            said("older turn"),
            said("mid-turn"),
            said("finish"),
            done(1),
        ],
    ));
    assert_eq!(blocks(&answer), before, "older records began mid-turn");
    assert_eq!(
        answer["state"]["earlier_ready"], true,
        "another page may complete it"
    );
    let answer = page.act(earlier);
    let read = sent(&answer, "read").pop().unwrap();
    assert_eq!(read["before"], 5);
}

#[test]
fn the_projection_is_bounded_and_says_when_earlier_cannot_help() {
    let mut page = Page::new();
    reach_selected(&mut page);
    let head = page.down(&head_of(SESSION, 9));
    let read = sent(&head, "read").pop().unwrap();
    let tag = read["tag"].as_u64().unwrap();
    page.down(&page_of(
        SESSION,
        tag,
        5,
        vec![started(1), said("older"), said("answer"), done(1)],
    ));
    page.down(&record(9, started(2)));

    let mut seq = 10;
    for index in 0..300 {
        page.down(&record(seq, said(&format!("line {index}"))));
        seq += 1;
    }
    let answer = page.down(&record(seq, done(2)));

    let all = blocks(&answer);
    assert_eq!(all.len(), crate::blocks::BLOCKS_MOST);
    assert!(
        all.iter()
            .any(|block| block["id"] == answer["state"]["seen_block"]),
        "the end stays"
    );
    assert_eq!(answer["state"]["partial"], true);
    assert_eq!(
        answer["state"]["older"], true,
        "the owner has older records"
    );
    assert_eq!(answer["state"]["earlier_ready"], false);

    let answer = page.act(json!({"type": "earlier", "session": SESSION}));
    assert!(sent(&answer, "read").is_empty(), "no invisible backfill");
    assert!(
        answer["state"]["notice"]
            .as_str()
            .unwrap()
            .contains("window's limit")
    );
}

#[test]
fn a_window_past_its_bound_keeps_its_records_and_stops_reading_back() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));

    let mut seq = 2;
    for _ in 0..600 {
        page.down(&record(seq, said("a line")));
        seq += 1;
    }
    let answer = page.down(&record(seq, done(1)));

    assert_eq!(
        answer["state"]["partial"], true,
        "the window holds less than the log"
    );
    assert_eq!(
        sent(&answer, "read").len(),
        0,
        "nothing is read back at a bound"
    );
    assert!(
        answer["state"]["seen_seq"].is_null(),
        "the turn has no visible footer"
    );
    let answer =
        page.act(json!({"type":"sight", "session": SESSION, "seq": seq.to_string(), "now_ms":0}));
    assert_eq!(answer["state"]["seen_due"], Value::Null);
    assert!(sent(&answer, "seen").is_empty());
}

#[test]
fn the_room_and_the_take_refuse_what_is_not_one_input() {
    let mut engine = Engine::new();

    assert!(engine.room(0).is_none(), "nothing is not a room");
    assert!(
        engine.room(ROOM_MOST + 1).is_none(),
        "past what a line may be"
    );
    assert!(
        engine.room(ROOM_MOST).is_some(),
        "the bound itself is a room"
    );
    assert!(
        engine.take(ROOM_MOST).is_none(),
        "a room of nothing but zeroes is no input"
    );
    assert!(engine.take(ROOM_MOST).is_none(), "a room is taken once");

    // The room given is the room taken, and it is taken all the same.
    let room = engine.room(4).expect("a room");
    room.copy_from_slice(b"!{}x");
    assert!(engine.take(3).is_none(), "a length that is not the room's");
    assert!(engine.take(4).is_none(), "the room was taken with it");

    let unknown = b"*lost";
    let room = engine.room(unknown.len() as u32).expect("a room");
    room.copy_from_slice(unknown);
    assert!(engine.take(unknown.len() as u32).is_none(), "no frame");

    let not_json = b"!{\"type\":";
    let room = engine.room(not_json.len() as u32).expect("a room");
    room.copy_from_slice(not_json);
    assert!(engine.take(not_json.len() as u32).is_none(), "unread JSON");

    // An action of a later version is no action of this one.
    let later = b"!{\"type\":\"fold\",\"block\":\"x\"}";
    let room = engine.room(later.len() as u32).expect("a room");
    room.copy_from_slice(later);
    assert!(
        engine.take(later.len() as u32).is_none(),
        "an action nobody asked for"
    );

    // What is taken is answered, with its length before it.
    let lost = b"!{\"type\":\"lost\"}";
    let room = engine.room(lost.len() as u32).expect("a room");
    room.copy_from_slice(lost);
    let answer = engine.take(lost.len() as u32).expect("an answer");
    let size = u32::from_le_bytes(answer[..4].try_into().expect("four bytes"));
    assert_eq!(usize::try_from(size).expect("a size"), answer.len() - 4);

    let state: Value = serde_json::from_slice(&answer[4..]).expect("JSON");
    assert_eq!(state["state"]["connection"], "offline");
    assert_eq!(state["reconnect"], json!(true));
}

#[test]
fn an_unrecognized_owner_line_leaves_the_page_and_prompt_intact() {
    let mut page = Page::new();
    reach_selected(&mut page);
    let sent = page.act(json!({"type": "send", "session": SESSION, "text": "held"}));
    assert!(sent["submitted"].as_bool().unwrap());

    let answer = page.exchange(br#"+{"type":"new_event"}"#).unwrap();
    assert_eq!(answer["up"], json!([]));
    assert_eq!(answer["state"]["connection"], "online");
    assert_eq!(answer["state"]["selected"], SESSION);
    assert!(
        answer["state"]["notice"]
            .as_str()
            .unwrap()
            .contains("could not read")
    );
    assert!(answer["state"]["pending"].is_object());
    assert_eq!(answer["state"]["pending"], sent["state"]["pending"]);
}

#[test]
fn a_line_may_arrive_with_the_line_feed_of_its_framing() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));

    // A line of the owner's may arrive with the line feed its framing left.
    let mut framed = b"+".to_vec();
    framed.extend_from_slice(serde_json::to_string(&hello()).expect("a line").as_bytes());
    framed.extend_from_slice(b"\r\n");

    let answer = page.exchange(&framed).expect("a line is taken");
    assert_eq!(
        sent(&answer, "watch").len(),
        1,
        "the greeting starts the watch"
    );
    assert_eq!(answer["state"]["connection"], "connecting");
}

#[test]
fn a_whole_draft_that_expands_in_json_still_fits_one_answer() {
    let mut page = Page::new();
    reach_selected(&mut page);
    let text = "\u{1}".repeat(lh_core::conversation::PROMPT_LIMIT);
    let answer = page.act(json!({"type": "send", "session": SESSION, "text": text}));
    assert_eq!(answer["submitted"], true);
    assert_eq!(sent(&answer, "prompt")[0]["text"], text);
    assert!(serde_json::to_vec(&answer).unwrap().len() <= crate::abi::ANSWER_MOST);
}

/// One block of an answer, by the name of the record that made it.
fn block(answer: &Value, id: &str) -> Value {
    blocks(answer)
        .into_iter()
        .find(|block| block["id"] == id)
        .unwrap_or_else(|| panic!("no block {id}"))
}

#[test]
fn a_call_block_states_what_it_ran_and_keeps_the_policy_it_was_asked_under() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));
    page.down(&record(
        2,
        record_of(json!({"type": "message", "message": {"role": "assistant", "tool_calls": [{
            "id": "a",
            "type": "function",
            "function": {"name": "shell", "arguments": "{\"command\":\"printf first\\nprintf second\"}"},
        }]}})),
    ));
    page.down(&record(
        3,
        record_of(json!({
            "type": "policy",
            "tool_call_id": "a",
            "decision": "ask",
            "why": "outside workspace",
        })),
    ));
    let answer = page.down(&record(
        4,
        record_of(json!({"type": "message", "message": {
            "role": "tool",
            "tool_call_id": "a",
            "content": "model saw this",
            "result": {"status": "exited", "exit_code": 1, "elapsed_ms": 200},
        }})),
    ));

    // A page folds the call itself: the statement is the summary it opens
    // with, and the reason, the request and the output stand below it.
    let call = block(&answer, "2:call0");
    assert_eq!(call["kind"], "call");
    assert_eq!(call["head"], "printf first · exit 1 · 0.2s");
    assert_eq!(
        call["text"],
        "outside workspace\nrequest · printf first\nprintf second\nmodel saw this"
    );
}

#[test]
fn a_list_of_work_states_what_it_holds_where_the_page_shows_it_unfolded() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));
    page.down(&record(
        2,
        record_of(json!({"type": "message", "message": {"role": "assistant", "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"ls\"}"}},
            {"id": "b", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"pwd\"}"}},
        ]}})),
    ));
    for (seq, id, code) in [(3, "a", 0), (4, "b", 1)] {
        page.down(&record(
            seq,
            record_of(json!({"type": "message", "message": {
                "role": "tool",
                "tool_call_id": id,
                "content": "said",
                "result": {"status": "exited", "exit_code": code},
            }})),
        ));
    }
    let answer = page.down(&record(5, done(1)));

    let work = block(&answer, "2:work1");
    assert_eq!(work["kind"], "work");
    assert_eq!(work["head"], "2 calls · 1 failed");
    assert_eq!(work["text"], "");

    // Every step it holds stays a leaf of the page, and nothing folds a fold.
    assert_eq!(block(&answer, "2:call0")["kind"], "call");
    assert_eq!(block(&answer, "2:call1")["kind"], "call");
}

#[test]
fn a_turn_end_carries_its_facts_and_its_ledger_apart() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));
    page.down(&record(2, said("done")));
    let answer = page.down(&record(3, done(1)));

    let footer = block(&answer, "footer:1:turn");
    assert_eq!(footer["kind"], "footer");
    assert_eq!(footer["head"], "0s · 00:00");
    assert_eq!(
        footer["text"],
        "ended · 1970-01-01 00:00\n0 in · 0 out · 0 cached"
    );

    // What a rewind left behind stands as the list it is, and says so.
    let answer = page.down(&record(4, record_of(json!({"type": "rewind", "to": 0}))));
    let rewound = block(&answer, "4:rewind");
    assert_eq!(rewound["kind"], "rewound");
    assert_eq!(rewound["head"], "rewound · 1 turn left behind");
}

#[test]
fn a_call_waiting_on_its_tool_claims_no_spawn_and_says_what_the_gate_allowed() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&status(Phase::Tool));
    page.down(&record(1, started(1)));
    page.down(&record(2, called("a")));
    let answer = page.down(&record(
        3,
        record_of(json!({"type": "policy", "tool_call_id": "a", "decision": "allow"})),
    ));

    // The log let it run; a tool is owed its result. Nothing says it started.
    let call = block(&answer, "2:call0");
    assert_eq!(call["head"], "ls -la");
    assert_eq!(call["text"], "");
    assert_eq!(call["active"], true);
}

#[test]
fn connect_utc_offset_shifts_rendered_footer_times() {
    let mut page = Page::new();
    page.act(json!({
        "type": "connect",
        "client": CLIENT,
        "utc_offset_seconds": 7200,
    }));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head_of(SESSION, 1));
    page.down(&record(1, started(1)));
    page.down(&record(2, said("done")));
    let answer = page.down(&record(3, done(1)));

    let footer = block(&answer, "footer:1:turn");
    assert_eq!(footer["head"], "0s · 02:00");
    assert_eq!(
        footer["text"],
        "ended · 1970-01-01 02:00\n0 in · 0 out · 0 cached"
    );

    // Extreme offsets are clamped to real timezone bounds (-12:00..=+14:00).
    for (raw, expected) in [
        (-999_999, "1969-12-31 12:00"),
        (999_999, "1970-01-01 14:00"),
    ] {
        let mut bounded = Page::new();
        bounded.act(json!({
            "type": "connect",
            "client": CLIENT,
            "utc_offset_seconds": raw,
        }));
        bounded.down(&hello());
        bounded.down(&briefs(vec![brief(SESSION)]));
        bounded.act(json!({"type": "select", "session": SESSION}));
        bounded.down(&head_of(SESSION, 1));
        bounded.down(&record(1, started(1)));
        bounded.down(&record(2, said("done")));
        let answer = bounded.down(&record(3, done(1)));

        let footer = block(&answer, "footer:1:turn");
        assert!(
            footer["text"]
                .as_str()
                .is_some_and(|text| text.starts_with(&format!("ended · {expected}\n"))),
            "raw={raw}: {footer:?}"
        );
    }
}

#[test]
fn answer_passes_trimmed_deny_note_ignores_allow_note_and_bounds_length() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&record(1, started(1)));
    page.down(&record(2, called("c1")));
    page.down(&status(Phase::Approval));
    let answer = page.down(&asked("c1"));
    let token = answer["state"]["question"]["token"]
        .as_str()
        .expect("a token")
        .to_owned();

    // Oversized note is refused without consuming the question.
    let too_long = "x".repeat(lh_core::conversation::PROMPT_LIMIT + 1);
    let answer = page.act(json!({
        "type": "answer",
        "session": SESSION,
        "token": token,
        "allow": false,
        "note": too_long,
    }));
    assert_eq!(sent(&answer, "answer").len(), 0);
    assert!(answer["state"]["question"].is_object());

    // Trimmed deny note is forwarded.
    let answer = page.act(json!({
        "type": "answer",
        "session": SESSION,
        "token": token,
        "allow": false,
        "note": "  use ls instead  ",
    }));
    let answered = sent(&answer, "answer");
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0]["approval"], "deny");
    assert_eq!(answered[0]["note"], "use ls instead");

    // Allow ignores any note.
    page.down(&record(3, called("c2")));
    let answer = page.down(&asked("c2"));
    let token = answer["state"]["question"]["token"]
        .as_str()
        .expect("a token")
        .to_owned();
    let answer = page.act(json!({
        "type": "answer",
        "session": SESSION,
        "token": token,
        "allow": true,
        "note": "ignored",
    }));
    let answered = sent(&answer, "answer");
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0]["approval"], "allow_once");
    assert!(answered[0]["note"].is_null());
}

#[test]
fn web_blocks_include_attached_media_labels() {
    let mut page = Page::new();
    reach_selected(&mut page);
    let media = lh_core::media::Media {
        kind: lh_core::media::Kind::Png,
        bytes: 4096,
        width: 1600,
        height: 900,
        sha256: "a".repeat(64),
        name: Some("chart.png".into()),
    };
    let mut user =
        lh_core::conversation::Message::text(lh_core::conversation::Role::User, "look".into());
    user.files.push(media);

    page.down(&record(1, Record::Started { turn: 1, at_ms: 0 }));
    let answer = page.down(&record(
        2,
        Record::Message {
            message: Box::new(user),
            input: None,
        },
    ));
    let blocks = answer["state"]["blocks"].as_array().expect("blocks array");
    let user_block = blocks
        .iter()
        .find(|b| b["kind"] == "you")
        .expect("user block");
    assert!(
        user_block["text"]
            .as_str()
            .unwrap()
            .contains("attached · chart.png, image/png 1600x900, 4 KiB"),
        "{user_block}"
    );
}

#[test]
fn done_settles_replayed_prompt_pending_state() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.act(json!({"type": "send", "session": SESSION, "text": "idempotent"}));

    // Lose the connection before Event::Record arrives, then reconnect to a
    // head with empty catchup so the prompt is replayed under a new tag.
    page.act(json!({"type": "lost"}));
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));

    let answer = page.down(&head_of(SESSION, 5));
    assert_eq!(answer["state"]["pending"]["uncertain"], json!(true));
    let answer = page.act(json!({"type": "retry_prompt"}));
    let prompts = sent(&answer, "prompt");
    assert_eq!(prompts.len(), 1);
    let replay_tag = prompts[0]["tag"].as_u64().expect("replay tag");
    assert!(answer["state"]["pending"].is_object());

    // Daemon deduplicates the replay and replies Down::Done { tag }.
    let answer = page.down(&Down::Done { tag: replay_tag });
    assert_eq!(
        answer["state"]["pending"],
        Value::Null,
        "Down::Done must clear pending on deduplicated replay"
    );

    // Sending a new prompt is no longer blocked.
    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "next"}));
    assert_eq!(sent(&answer, "prompt").len(), 1);
}

#[test]
fn offline_phase_renders_distinct_from_retrying() {
    let mut page = Page::new();
    reach_selected(&mut page);

    let offline = page.down(&status(Phase::Offline));
    assert_eq!(
        offline["state"]["phase"],
        json!({"label": "offline", "active": false})
    );

    let retrying = page.down(&status(Phase::Retrying));
    assert_eq!(
        retrying["state"]["phase"],
        json!({"label": "retrying", "active": false})
    );
}

#[test]
fn hot_mirror_lru_switches_instantly_and_evicts_least_recently_used() {
    let mut page = Page::new();
    let names: Vec<String> = (0..=crate::coordinator::HOT_MIRRORS)
        .map(|i| format!("s{i}"))
        .collect();
    let all_briefs: Vec<Brief> = names.iter().map(|id| brief(id)).collect();

    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(all_briefs));

    // Populate HOT_MIRRORS sessions (s0..s5).
    for id in &names[..crate::coordinator::HOT_MIRRORS] {
        let sub = page.act(json!({"type": "select", "session": id}));
        assert_eq!(sent(&sub, "subscribe").len(), 1);
        assert_eq!(sent(&sub, "leave").len(), 0);
        page.down(&head_of(id, 0));
        page.down(&Down::Event {
            session: id.clone(),
            event: Event::Record {
                seq: 0,
                record: Arc::new(started(1)),
            },
        });
        page.down(&Down::Event {
            session: id.clone(),
            event: Event::Record {
                seq: 1,
                record: Arc::new(said(&format!("hello {id}"))),
            },
        });
    }

    // Switching back to s0 is instant: no subscribe, transcript already present!
    let back = page.act(json!({"type": "select", "session": "s0"}));
    assert_eq!(sent(&back, "subscribe").len(), 0);
    assert_eq!(sent(&back, "leave").len(), 0);
    assert_eq!(back["state"]["ready"], json!(true));
    assert!(!blocks(&back).is_empty());

    // Selecting the 7th session evicts s1 (least recently used since s0 was touched).
    let seventh =
        page.act(json!({"type": "select", "session": &names[crate::coordinator::HOT_MIRRORS]}));
    let leaves = sent(&seventh, "leave");
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0]["session"], "s1");
    assert_eq!(
        sent(&seventh, "subscribe")[0]["session"],
        names[crate::coordinator::HOT_MIRRORS]
    );
}

#[test]
fn pooled_window_bytes_evicts_inactive_hot_mirror_before_trimming_active() {
    let mut coordinator = crate::coordinator::Coordinator::with_pool_bytes(1_200);
    let act = |c: &mut crate::coordinator::Coordinator, value: Value| -> Value {
        let mut framed = vec![b'!'];
        framed.extend_from_slice(value.to_string().as_bytes());
        let out = c.take(&framed).expect("answer");
        serde_json::from_slice(&out).expect("json")
    };
    let down = |c: &mut crate::coordinator::Coordinator, msg: &Down| -> Value {
        let mut framed = vec![b'+'];
        framed.extend_from_slice(&serde_json::to_vec(msg).expect("encode"));
        let out = c.take(&framed).expect("answer");
        serde_json::from_slice(&out).expect("json")
    };

    act(
        &mut coordinator,
        json!({"type": "connect", "client": CLIENT}),
    );
    down(&mut coordinator, &hello());
    down(&mut coordinator, &briefs(vec![brief("s1"), brief("s2")]));

    // Fill s1 with ~600 bytes of records.
    act(&mut coordinator, json!({"type": "select", "session": "s1"}));
    down(&mut coordinator, &head_of("s1", 0));
    down(
        &mut coordinator,
        &Down::Event {
            session: "s1".into(),
            event: Event::Record {
                seq: 0,
                record: Arc::new(said(&"a".repeat(500))),
            },
        },
    );

    // Switch to s2 and push total bytes across s1 + s2 past the 1200-byte pool.
    act(&mut coordinator, json!({"type": "select", "session": "s2"}));
    down(&mut coordinator, &head_of("s2", 0));
    let answer = down(
        &mut coordinator,
        &Down::Event {
            session: "s2".into(),
            event: Event::Record {
                seq: 0,
                record: Arc::new(said(&"b".repeat(800))),
            },
        },
    );

    // s1 (inactive) was evicted to keep total bytes under the pool budget.
    let leaves = sent(&answer, "leave");
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0]["session"], "s1");
    assert_eq!(answer["state"]["partial"], json!(false));
}

#[test]
fn fault_retry_and_phase_labels_are_surfaced_in_state() {
    let mut page = Page::new();
    reach_selected(&mut page);

    let req = page.down(&status(Phase::Requested));
    assert_eq!(
        req["state"]["phase"],
        json!({"label": "request", "active": true})
    );
    assert_eq!(req["state"]["retry"], Value::Null);

    let writing = page.down(&status(Phase::Generating));
    assert_eq!(
        writing["state"]["phase"],
        json!({"label": "writing", "active": true})
    );

    let retrying = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: Some(Status {
                run: 1,
                phase: Phase::Retrying,
                phase_elapsed_ms: 0,
                turn_started_unix_ms: 0,
                turn_elapsed_ms: 0,
                attempt: 2,
                retry: Some(lh_core::status::Retry {
                    in_ms: 4_500,
                    attempt: 2,
                }),
                call: None,
            }),
            runtime: Default::default(),
        },
    });
    assert_eq!(
        retrying["state"]["phase"],
        json!({"label": "retrying", "active": false})
    );
    assert_eq!(
        retrying["state"]["retry"],
        json!({"attempt": 2, "in_ms": 4_500})
    );

    let faulted = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Fault(lh_session::protocol::WireError::new(
            "DiskFull",
            "could not write session log",
            None,
        )),
    });
    assert_eq!(faulted["state"]["fault"], "could not write session log");
}

#[test]
fn withdrawn_own_prompt_recovers_draft_in_state() {
    let mut page = Page::new();
    reach_selected(&mut page);

    // Queue a prompt from this client.
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 1,
            record: Arc::new(input(CLIENT, 1, "recover me")),
        },
    });

    // Owner withdraws the queued prompt (e.g. after a failed/stopped turn).
    let answer = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 2,
            record: Arc::new(Record::Withdrawn { inputs: vec![1] }),
        },
    });
    assert_eq!(
        answer["state"]["withdrawn"],
        json!({"session": SESSION, "text": "recover me"})
    );
    assert!(
        answer["state"]["notice"]
            .as_str()
            .is_some_and(|n| n.contains("back in the draft"))
    );

    // One-shot: next exchange clears withdrawn.
    let next = page.down(&status(Phase::Thinking));
    assert_eq!(next["state"]["withdrawn"], Value::Null);
}

#[test]
fn calling_preview_uses_shared_statement_without_web_override() {
    let mut page = Page::new();
    reach_selected(&mut page);
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 1,
            record: Arc::new(started(1)),
        },
    });
    page.down(&status(Phase::Generating));
    let answer = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Live(lh_session::machine::Live::Delta(
            lh_session::machine::Delta::Call,
        )),
    });
    let calling = blocks(&answer)
        .into_iter()
        .find(|b| b["id"] == "calling")
        .expect("calling block");
    assert_eq!(calling["head"], "call");
}

#[test]
fn lost_and_reconnect_with_multiple_hot_mirrors_and_background_pending() {
    let mut page = Page::new();
    reach_selected_among(&mut page, &["other"]);

    // Send a prompt on SESSION, then switch to "other" while it is still pending.
    page.act(json!({"type": "send", "session": SESSION, "text": "in flight"}));
    page.act(json!({"type": "select", "session": "other"}));
    page.down(&head_of("other", 0));

    // Connection drops: both hot mirrors lose live state and pending becomes uncertain.
    let lost = page.act(json!({"type": "lost"}));
    assert_eq!(lost["state"]["pending"]["session"], SESSION);
    assert_eq!(lost["state"]["pending"]["uncertain"], json!(true));

    // Reconnect: "other" re-subscribes automatically; SESSION waits until selected.
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    let online = page.down(&briefs(vec![brief(SESSION), brief("other")]));
    assert_eq!(sent(&online, "subscribe").len(), 1);
    assert_eq!(sent(&online, "subscribe")[0]["session"], "other");
    page.down(&head_of("other", 0));

    // Switch back to SESSION: it subscribes with `after`, catches up, and replays.
    let back = page.act(json!({"type": "select", "session": SESSION}));
    let subs = sent(&back, "subscribe");
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0]["session"], SESSION);
    assert_eq!(subs[0]["after"], json!(1));

    let replayed = page.down(&head_of(SESSION, 1));
    let prompts = sent(&replayed, "prompt");
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["session"], SESSION);
    assert_eq!(prompts[0]["text"], "in flight");
}

#[test]
fn gone_and_deleted_on_background_hot_mirror_leaves_and_strands_pending() {
    let mut page = Page::new();
    reach_selected_among(&mut page, &["other", "third"]);

    // Populate "other" and send a prompt on SESSION, then switch to "other".
    page.act(json!({"type": "send", "session": SESSION, "text": "stranded bg"}));
    page.act(json!({"type": "select", "session": "other"}));
    page.down(&head_of("other", 0));

    // SESSION departs via Gone while "other" is selected.
    let gone = page.down(&Down::Gone {
        sessions: vec![SESSION.into()],
    });
    assert_eq!(gone["state"]["selected"], "other", "selected stays intact");
    assert_eq!(sent(&gone, "leave")[0]["session"], SESSION);
    assert_eq!(gone["state"]["pending"], Value::Null);
    assert_eq!(gone["state"]["recovered"]["session"], SESSION);
    assert_eq!(gone["state"]["recovered"]["text"], "stranded bg");

    // Populate "third", switch back to "other", and delete "third" in the background.
    page.act(json!({"type": "select", "session": "third"}));
    page.down(&head_of("third", 0));
    page.act(json!({"type": "select", "session": "other"}));

    let deleted = page.down(&Down::Deleted {
        sessions: vec!["third".into()],
    });
    assert_eq!(deleted["state"]["selected"], "other");
    assert_eq!(sent(&deleted, "leave")[0]["session"], "third");
}

#[test]
fn withdrawn_on_background_hot_mirror_and_on_gap() {
    let mut page = Page::new();
    reach_selected_among(&mut page, &["other"]);

    // Queue a prompt on SESSION, then switch to "other".
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 1,
            record: Arc::new(input(CLIENT, 1, "bg prompt")),
        },
    });
    page.act(json!({"type": "select", "session": "other"}));
    page.down(&head_of("other", 0));

    // Out-of-order Record::Withdrawn (Gap) must NOT emit withdrawn or notice.
    let gap = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 99,
            record: Arc::new(Record::Withdrawn { inputs: vec![1] }),
        },
    });
    assert_eq!(gap["state"]["withdrawn"], Value::Null);
    assert_eq!(gap["state"]["notice"], Value::Null);

    // Re-subscribe SESSION cleanly by switching to it and back, then withdraw in-order in background.
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head_of(SESSION, 1));
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 1,
            record: Arc::new(input(CLIENT, 2, "bg prompt 2")),
        },
    });
    page.act(json!({"type": "select", "session": "other"}));

    let bg = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 2,
            record: Arc::new(Record::Withdrawn { inputs: vec![2] }),
        },
    });
    assert_eq!(
        bg["state"]["withdrawn"],
        json!({"session": SESSION, "text": "bg prompt 2"})
    );
    assert!(
        bg["state"]["notice"]
            .as_str()
            .is_some_and(|n| n.starts_with(&format!("{SESSION}: "))),
        "background withdrawal notice must name its session: {:?}",
        bg["state"]["notice"]
    );
}

#[test]
fn pooled_window_bytes_trims_inactive_pending_mirror_instead_of_evicting() {
    let mut coordinator = crate::coordinator::Coordinator::with_pool_bytes(1_200);
    let act = |c: &mut crate::coordinator::Coordinator, value: Value| -> Value {
        let mut framed = vec![b'!'];
        framed.extend_from_slice(value.to_string().as_bytes());
        let out = c.take(&framed).expect("answer");
        serde_json::from_slice(&out).expect("json")
    };
    let down = |c: &mut crate::coordinator::Coordinator, msg: &Down| -> Value {
        let mut framed = vec![b'+'];
        framed.extend_from_slice(&serde_json::to_vec(msg).expect("encode"));
        let out = c.take(&framed).expect("answer");
        serde_json::from_slice(&out).expect("json")
    };

    act(
        &mut coordinator,
        json!({"type": "connect", "client": CLIENT}),
    );
    down(&mut coordinator, &hello());
    down(&mut coordinator, &briefs(vec![brief("s1"), brief("s2")]));

    // Fill s1 with ~600 bytes AND leave a pending prompt on s1.
    act(&mut coordinator, json!({"type": "select", "session": "s1"}));
    down(&mut coordinator, &head_of("s1", 0));
    down(
        &mut coordinator,
        &Down::Event {
            session: "s1".into(),
            event: Event::Record {
                seq: 0,
                record: Arc::new(said(&"a".repeat(500))),
            },
        },
    );
    act(
        &mut coordinator,
        json!({"type": "send", "session": "s1", "text": "hold me"}),
    );

    // Switch to s2 and push total bytes past 1200.
    act(&mut coordinator, json!({"type": "select", "session": "s2"}));
    down(&mut coordinator, &head_of("s2", 0));
    let answer = down(
        &mut coordinator,
        &Down::Event {
            session: "s2".into(),
            event: Event::Record {
                seq: 0,
                record: Arc::new(said(&"b".repeat(800))),
            },
        },
    );

    // s1 must NOT be evicted (no Up::Leave), and its pending prompt stays alive.
    assert_eq!(sent(&answer, "leave").len(), 0);
    assert_eq!(answer["state"]["pending"]["session"], "s1");
    assert_eq!(answer["state"]["partial"], json!(false));
}

#[test]
fn dirty_sections_omit_unchanged_payloads_and_resync_on_change_or_connect() {
    let mut page = Page::new();
    let initial = page.act(json!({"type": "connect", "client": CLIENT}));
    assert!(initial["state"].get("sessions").is_some());
    assert!(initial["state"].get("known").is_some());
    assert!(initial["state"].get("blocks").is_some());
    assert!(initial["state"].get("profiles").is_some());
    assert!(initial["state"].get("commands").is_some());

    // Hello does not dirty roster, blocks, profiles, or commands.
    let after_hello = page.down(&hello());
    assert!(after_hello["state"].get("sessions").is_none());
    assert!(after_hello["state"].get("known").is_none());
    assert!(after_hello["state"].get("blocks").is_none());
    assert!(after_hello["state"].get("profiles").is_none());
    assert!(after_hello["state"].get("commands").is_none());

    // Briefs dirties roster only (sessions + known), not blocks or profiles.
    let after_briefs = page.down(&briefs(vec![brief("s1"), brief("s2")]));
    assert!(after_briefs["state"].get("sessions").is_some());
    assert!(after_briefs["state"].get("known").is_some());
    assert!(after_briefs["state"].get("blocks").is_none());
    assert!(after_briefs["state"].get("profiles").is_none());

    // Selecting a session dirties roster and blocks.
    let selected = page.act(json!({"type": "select", "session": "s1"}));
    assert!(selected["state"].get("sessions").is_some());
    assert!(selected["state"].get("blocks").is_some());
    assert!(selected["state"].get("profiles").is_none());

    // Event on selected session dirties blocks only, not roster or profiles.
    let after_head = page.down(&head_of("s1", 0));
    assert!(after_head["state"].get("blocks").is_some());
    assert!(after_head["state"].get("sessions").is_none());
    assert!(after_head["state"].get("profiles").is_none());

    // Sight with no state change omits all heavy sections.
    let after_sight = page.act(json!({"type": "sight", "now_ms": 100.0}));
    assert!(after_sight["state"].get("sessions").is_none());
    assert!(after_sight["state"].get("blocks").is_none());
    assert!(after_sight["state"].get("profiles").is_none());

    // Reconnect forces full resync of all heavy sections.
    let resync = page.act(json!({"type": "connect", "client": CLIENT}));
    assert!(resync["state"].get("sessions").is_some());
    assert!(resync["state"].get("known").is_some());
    assert!(resync["state"].get("blocks").is_some());
    assert!(resync["state"].get("profiles").is_some());
    assert!(resync["state"].get("commands").is_some());
}

#[test]
fn zoom_defaults_to_steps_and_cycles_or_sets_explicit_levels() {
    let mut page = Page::new();
    let initial = page.act(json!({"type": "connect", "client": CLIENT}));
    assert_eq!(initial["state"]["zoom"], "steps");

    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head_of(SESSION, 0));

    // Cycle: steps -> everything -> story -> steps.
    let all = page.act(json!({"type": "zoom"}));
    assert_eq!(all["state"]["zoom"], "everything");
    assert!(all["state"].get("blocks").is_some());

    let story = page.act(json!({"type": "zoom"}));
    assert_eq!(story["state"]["zoom"], "story");

    let steps = page.act(json!({"type": "zoom"}));
    assert_eq!(steps["state"]["zoom"], "steps");

    // Explicit modes including `summary` alias, `more`, and `less`.
    let summary = page.act(json!({"type": "zoom", "mode": "summary"}));
    assert_eq!(summary["state"]["zoom"], "story");

    let more = page.act(json!({"type": "zoom", "mode": "more"}));
    assert_eq!(more["state"]["zoom"], "steps");

    let less = page.act(json!({"type": "zoom", "mode": "less"}));
    assert_eq!(less["state"]["zoom"], "story");

    let explicit_all = page.act(json!({"type": "zoom", "mode": "all"}));
    assert_eq!(explicit_all["state"]["zoom"], "everything");
}

#[test]
fn glance_and_runtime_metadata_strip_surfaces_profile_model_effort_context_and_cache() {
    use lh_core::{
        model::{CacheTtl, Effort},
        usage::Usage,
    };
    use lh_session::protocol::Runtime;

    let mut page = Page::new();
    page.act(json!({
        "type": "connect",
        "client": CLIENT,
        "wall_ms": 1_060_000u64,
    }));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));

    let mut glance = Glance {
        profile: "dev".into(),
        model: "claude-opus".into(),
        effort: Some(Effort::High),
        measured: Usage::from_anthropic(100, 10, None, None, None),
        measured_ms: 1_000_000,
        cold_usd: Some(0.12),
        cache_ttl: Some(CacheTtl::FiveMinutes),
        ..Glance::default()
    };
    glance.usage.cost_usd = 0.42;
    glance.usage.priced = true;

    let runtime = Runtime {
        can_compact: true,
        context_used: Some(12_000),
        context_tokens: Some(200_000),
        pending_settings: true,
        ..Runtime::default()
    };

    let answer = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime,
            catchup: Vec::new(),
        },
    });

    let meta = &answer["state"]["meta"];
    assert_eq!(meta["profile"], "dev");
    assert_eq!(meta["model"], "claude-opus");
    assert_eq!(meta["effort"], "high");
    assert_eq!(meta["cost"], "$0.42");
    assert_eq!(meta["context_used"], 12_000);
    assert_eq!(meta["context_tokens"], 200_000);
    assert_eq!(meta["cache_warmth"], "warm 4m");
    assert_eq!(meta["can_compact"], true);
    assert_eq!(meta["pending_settings"], true);
    assert_eq!(meta["queued"], 0);

    // Advance wall_ms past Short TTL (5 min = 300_000 ms) -> cold with cost.
    let cold = page.act(json!({
        "type": "sight",
        "now_ms": 500.0,
        "wall_ms": 1_500_000u64,
    }));
    assert_eq!(cold["state"]["meta"]["cache_warmth"], "cold $0.12");
}

#[test]
fn milestone_b_c_protocol_actions_emit_expected_up_lines_and_handle_replies() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief("s1"), brief("s2")]));
    page.act(json!({"type": "select", "session": "s1"}));

    let mut glance = Glance::default();
    glance.queue.push(accepted(CLIENT, 7, "queued item"));
    page.down(&Down::Event {
        session: "s1".into(),
        event: Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    });

    // Warm + double-warm guard + Done notice.
    let warmed = page.act(json!({"type": "warm", "session": "s1"}));
    let warm_lines = sent(&warmed, "warm");
    assert_eq!(warm_lines.len(), 1);
    assert_eq!(warm_lines[0]["session"], "s1");
    let warm_tag = warm_lines[0]["tag"].as_u64().unwrap();
    let again = page.act(json!({"type": "warm", "session": "s1"}));
    assert_eq!(sent(&again, "warm").len(), 0);
    let done = page.down(&Down::Done { tag: warm_tag });
    assert_eq!(done["state"]["notice"], "cache warmed");

    // Withdraw latest queued prompt when inputs is omitted.
    let withdrew = page.act(json!({"type": "withdraw", "session": "s1"}));
    let wd_lines = sent(&withdrew, "withdraw");
    assert_eq!(wd_lines.len(), 1);
    assert_eq!(wd_lines[0]["inputs"], json!([7]));

    // Compact with trimmed focus.
    let compacted =
        page.act(json!({"type": "compact", "session": "s1", "focus": "  keep tests  "}));
    let cmp_lines = sent(&compacted, "compact");
    assert_eq!(cmp_lines.len(), 1);
    assert_eq!(cmp_lines[0]["focus"], "keep tests");

    // Rewind valid + invalid.
    let bad_rewind = page.act(json!({"type": "rewind", "session": "s1", "to": "nope"}));
    assert_eq!(sent(&bad_rewind, "rewind").len(), 0);
    let rewound = page.act(json!({"type": "rewind", "session": "s1", "to": "4"}));
    let rw_lines = sent(&rewound, "rewind");
    assert_eq!(rw_lines.len(), 1);
    assert_eq!(rw_lines[0]["to"], 4);

    // Set rename / effort / profile.
    let set = page.act(json!({
        "type": "set",
        "session": "s1",
        "name": "refactor",
        "effort": "high",
        "profile": "fast",
    }));
    let set_lines = sent(&set, "set");
    assert_eq!(set_lines.len(), 1);
    assert_eq!(set_lines[0]["name"], "refactor");
    assert_eq!(set_lines[0]["effort"], "high");
    assert_eq!(set_lines[0]["profile"], "fast");

    // Archive and Delete.
    let archived = page.act(json!({"type": "archive", "session": "s2"}));
    assert_eq!(sent(&archived, "archive")[0]["session"], "s2");
    let deleted = page.act(json!({"type": "delete", "session": "s2"}));
    assert_eq!(sent(&deleted, "delete")[0]["session"], "s2");

    // Fork -> Down::Created switches to forked session.
    let forked = page.act(json!({"type": "fork", "session": "s1"}));
    let fork_lines = sent(&forked, "fork");
    assert_eq!(fork_lines.len(), 1);
    let fork_tag = fork_lines[0]["tag"].as_u64().unwrap();
    let created = page.down(&Down::Created {
        tag: fork_tag,
        session: "s1-fork".into(),
    });
    assert_eq!(created["state"]["selected"], "s1-fork");
    assert_eq!(created["state"]["creating"], false);

    // Recall -> Down::Recall surfaces prompts and omits on next exchange.
    let recall_req = page.act(json!({"type": "recall"}));
    let recall_tag = sent(&recall_req, "recall")[0]["tag"].as_u64().unwrap();
    let recalled = page.down(&Down::Recall {
        tag: recall_tag,
        prompts: vec!["first".into(), "second".into()],
    });
    assert_eq!(recalled["state"]["recall"], json!(["first", "second"]));
    let after = page.act(json!({"type": "sight", "now_ms": 10.0}));
    assert!(after["state"].get("recall").is_none());
}

#[test]
fn loadable_and_at_mount_mentions_attach_files_to_prompts() {
    use lh_session::protocol::Loadable;

    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));

    // Head with non-empty profile automatically requests Up::Loadable.
    let glance = Glance {
        profile: "dev".into(),
        ..Glance::default()
    };
    let head = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    });
    let loadable_lines = sent(&head, "loadable");
    assert_eq!(loadable_lines.len(), 1);
    assert_eq!(loadable_lines[0]["profile"], "dev");
    let tag = loadable_lines[0]["tag"].as_u64().unwrap();

    // Down::Loadable filters out unspellable names (with spaces).
    let listed = page.down(&Down::Loadable {
        tag,
        files: vec![
            Loadable {
                name: "skill/review.md".into(),
                about: "code review".into(),
            },
            Loadable {
                name: "bad name/file.md".into(),
                about: "unspellable".into(),
            },
        ],
    });
    assert_eq!(
        listed["state"]["loadable"],
        json!([{"name": "skill/review.md", "about": "code review"}])
    );

    // Sending a prompt mentioning @skill/review.md attaches it in Up::Prompt.load.
    let send = page.act(json!({
        "type": "send",
        "session": SESSION,
        "text": "Please run @skill/review.md. Also ignore @unknown/file.md",
    }));
    let prompts = sent(&send, "prompt");
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["load"], json!(["skill/review.md"]));
}

#[test]
fn next_waiting_and_before_navigate_sessions_matching_tui() {
    use lh_session::roster::Ended;

    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());

    let mut asking = brief("s-ask");
    asking.phase = Some(Phase::Approval);
    let mut failed = brief("s-fail");
    failed.ended = Some(Ended {
        seq: 1,
        outcome: lh_session::record::Outcome::Failed,
        error: Some("boom".into()),
        said: None,
    });
    let idle = brief("s-idle");

    page.down(&briefs(vec![idle, failed, asking]));

    // NextWaiting picks highest-priority waiting session (s-ask), then s-fail, then wraps.
    let first = page.act(json!({"type": "next_waiting"}));
    assert_eq!(first["state"]["selected"], "s-ask");

    let second = page.act(json!({"type": "next_waiting"}));
    assert_eq!(second["state"]["selected"], "s-fail");

    // Before switches back to s-ask.
    let back = page.act(json!({"type": "before"}));
    assert_eq!(back["state"]["selected"], "s-ask");

    // NextWaiting with back=true goes to s-fail.
    let prev = page.act(json!({"type": "next_waiting", "back": true}));
    assert_eq!(prev["state"]["selected"], "s-fail");
}

#[test]
fn notify_fires_only_on_attention_transition_from_running_or_idle() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());

    // Initial snapshot does NOT emit notify even if a session is already asking.
    let mut running = brief("s1");
    running.phase = Some(Phase::Tool);
    let mut already_asking = brief("s2");
    already_asking.phase = Some(Phase::Approval);
    let snap = page.down(&briefs(vec![running, already_asking.clone()]));
    assert!(snap.get("notify").is_none());

    // Transition s1 from Running -> Asking emits notify.
    let mut now_asking = brief("s1");
    now_asking.phase = Some(Phase::Approval);
    let notified = page.down(&briefs(vec![now_asking.clone()]));
    let text = notified["notify"]
        .as_str()
        .expect("notify emitted on Running -> Asking");
    assert!(text.contains("s1"), "notify names session: {text}");

    // Repeating Asking -> Asking does NOT re-emit notify.
    let repeat = page.down(&briefs(vec![now_asking]));
    assert!(repeat.get("notify").is_none());

    // Transitioning Asking -> Idle does NOT emit notify.
    let back_idle = page.down(&briefs(vec![brief("s1")]));
    assert!(back_idle.get("notify").is_none());
}

#[test]
fn palette_commands_excludes_unsupported_web_commands() {
    let mut page = Page::new();
    let initial = page.act(json!({"type": "connect", "client": CLIENT}));
    let names: Vec<&str> = initial["state"]["commands"]
        .as_array()
        .expect("commands exported on initial connect")
        .iter()
        .filter_map(|cmd| cmd["name"].as_str())
        .collect();

    for omitted in ["edit", "quit", "shell", "mcp", "agent"] {
        assert!(
            !names.contains(&omitted),
            "unsupported command {omitted:?} should not be advertised in web palette"
        );
    }
    for present in [
        "warm", "withdraw", "compact", "rewind", "fork", "archive", "delete", "zoom",
    ] {
        assert!(
            names.contains(&present),
            "expected command {present:?} in web palette"
        );
    }
}

#[test]
fn event_gap_on_selected_session_marks_blocks_dirty_and_clears_live_blocks() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head_of(SESSION, 0));
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 0,
            record: Arc::new(Record::Started { turn: 1, at_ms: 0 }),
        },
    });
    page.down(&status(Phase::Generating));

    // Stream a live delta so `saying` block is present.
    let live = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Live(Live::Delta(lh_session::machine::Delta::Text(
            "streaming".into(),
        ))),
    });
    assert!(
        blocks(&live).iter().any(|b| b["id"] == "saying"),
        "expected live saying block before gap"
    );

    // Send a gapped record (seq 5 when next is 0): clears live blocks and must emit blocks.
    let gapped = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 5,
            record: Arc::new(said("future")),
        },
    });
    assert!(
        gapped["state"].get("blocks").is_some(),
        "EventOutcome::Gap must mark blocks_dirty so stale live blocks are cleared"
    );
    assert!(
        !blocks(&gapped).iter().any(|b| b["id"] == "saying"),
        "stale live saying block must be removed on gap"
    );
}

#[test]
fn answer_most_overflow_keeps_sessions_known_synced_and_clears_dirty_loadable_recall() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head_of(SESSION, 0));

    // Ask for recall and reply with a payload larger than ANSWER_MOST (2 MiB).
    let req = page.act(json!({"type": "recall"}));
    let tag = sent(&req, "recall")[0]["tag"].as_u64().unwrap();
    let huge = vec!["x".repeat(100_000); 25];
    let overflow = page.down(&Down::Recall { tag, prompts: huge });

    // Non-blocks fallback emits empty recall (not omitted) and does not invent sessions/known.
    assert_eq!(overflow["state"]["recall"], json!([]));
    assert!(overflow["state"].get("sessions").is_none());
    assert!(overflow["state"].get("known").is_none());
    assert!(overflow["state"]["notice"].as_str().is_some());
}

#[test]
fn explicit_loadable_clears_stale_files_and_is_not_clobbered_by_flow() {
    use lh_session::protocol::Loadable;

    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));

    // Head for profile "dev" auto-requests Up::Loadable("dev").
    let head = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Head {
            next: 0,
            glance: Box::new(Glance {
                profile: "dev".into(),
                ..Glance::default()
            }),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    });
    let dev_tag = sent(&head, "loadable")[0]["tag"].as_u64().unwrap();
    page.down(&Down::Loadable {
        tag: dev_tag,
        files: vec![Loadable {
            name: "skill/dev.md".into(),
            about: "dev skill".into(),
        }],
    });

    // Explicit Action::Loadable for another profile clears stale files immediately.
    let req = page.act(json!({"type": "loadable", "profile": "ops"}));
    assert_eq!(req["state"]["loadable"], json!([]));
    let ops_tag = sent(&req, "loadable")[0]["tag"].as_u64().unwrap();

    // While ops is active/in-flight, sending to the "dev" session must NOT attach stale files.
    let send_in_flight = page.act(json!({
        "type": "send",
        "session": SESSION,
        "text": "check @skill/dev.md",
    }));
    let prompt_up = &sent(&send_in_flight, "prompt")[0];
    assert!(prompt_up.get("load").is_none() || prompt_up["load"] == json!([]));

    // Down::Loadable for "ops" must NOT be immediately clobbered by flow() re-requesting "dev".
    let ops_reply = page.down(&Down::Loadable {
        tag: ops_tag,
        files: vec![Loadable {
            name: "skill/ops.md".into(),
            about: "ops skill".into(),
        }],
    });
    assert_eq!(sent(&ops_reply, "loadable").len(), 0);
    assert_eq!(
        ops_reply["state"]["loadable"],
        json!([{"name": "skill/ops.md", "about": "ops skill"}])
    );
}

#[test]
fn cache_warmth_is_absent_without_wall_clock() {
    use lh_core::{model::CacheTtl, usage::Usage};

    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));

    let answer = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Head {
            next: 0,
            glance: Box::new(Glance {
                profile: "dev".into(),
                measured: Usage::from_anthropic(100, 10, None, None, None),
                measured_ms: 1_000_000,
                cache_ttl: Some(CacheTtl::FiveMinutes),
                ..Glance::default()
            }),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    });
    assert!(
        answer["state"]["meta"].get("cache_warmth").is_none(),
        "must not invent warm duration without wall_ms"
    );
}

#[test]
fn withdraw_of_another_clients_queued_prompt_recovers_draft_text() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));

    let mut glance = Glance::default();
    glance
        .queue
        .push(accepted("fedcba9876543210", 9, "from another tab"));
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: Some(Status {
                run: 1,
                phase: Phase::Thinking,
                phase_elapsed_ms: 0,
                turn_started_unix_ms: 0,
                turn_elapsed_ms: 0,
                attempt: 0,
                retry: None,
                call: None,
            }),
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    });

    let wd = page.act(json!({"type": "withdraw", "session": SESSION}));
    assert_eq!(sent(&wd, "withdraw")[0]["inputs"], json!([9]));

    let recovered = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 0,
            record: Arc::new(Record::Withdrawn { inputs: vec![9] }),
        },
    });
    assert_eq!(
        recovered["state"]["withdrawn"],
        json!({"session": SESSION, "text": "from another tab"})
    );
}

#[test]
fn set_action_supports_shell_and_switch() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));

    let set = page.act(json!({
        "type": "set",
        "session": SESSION,
        "shell": {"name": "sh", "words": ["ssh", "box"]},
        "switch": {"tool": "mcp", "name": "slack", "on": false},
    }));
    let lines = sent(&set, "set");
    assert_eq!(lines.len(), 1);
    assert_eq!(
        lines[0]["shell"],
        json!({"name": "sh", "words": ["ssh", "box"]})
    );
    assert_eq!(
        lines[0]["switch"],
        json!({"tool": "mcp", "name": "slack", "on": false})
    );
}

#[test]
fn manual_withdraw_racing_done_still_reports_withdrawn_notice() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));

    let mut glance = Glance::default();
    glance.queue.push(accepted(CLIENT, 9, "queued prompt"));
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: Some(Status {
                run: 1,
                phase: Phase::Thinking,
                phase_elapsed_ms: 0,
                turn_started_unix_ms: 0,
                turn_elapsed_ms: 0,
                attempt: 0,
                retry: None,
                call: None,
            }),
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    });

    let wd = page.act(json!({"type": "withdraw", "session": SESSION}));
    assert_eq!(sent(&wd, "withdraw")[0]["inputs"], json!([9]));

    // Turn finishes before Record::Withdrawn arrives, clearing mirror status.
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: None,
            runtime: Default::default(),
        },
    });

    let recovered = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Record {
            seq: 0,
            record: Arc::new(Record::Withdrawn { inputs: vec![9] }),
        },
    });
    assert_eq!(
        recovered["state"]["withdrawn"],
        json!({"session": SESSION, "text": "queued prompt"})
    );
    assert_eq!(
        recovered["state"]["notice"],
        json!("withdrawn: back in the draft")
    );
}

#[test]
fn request_loadable_without_selected_session_sets_notice_and_sends_nothing() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));

    let answer = page.act(json!({"type": "loadable"}));
    assert!(sent(&answer, "loadable").is_empty());
    assert_eq!(
        answer["state"]["notice"],
        json!("not read: no session is open")
    );
}
