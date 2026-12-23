//! Fixtures: one page and one owner, with no socket, no clock and no
//! provider.
//!
//! The page is driven as a browser drives it — a room, the bytes, the take,
//! the answer's length and JSON — and the owner is driven as the stream
//! delivers it: whole lines of the protocol, built by the protocol's own
//! types, so that a fixture cannot drift from what `lh serve` writes.
use crate::abi::{Engine, ROOM_MOST};
use lh_client::{
    protocol::{Down, Event, Glance, Live, Offer, Uploaded, UploadedKind, VERSION},
    record::{Accepted, Record, Seq},
    roster::Brief,
};
use lh_core::time::Wall;
use lh_core::tool::Builtin;
use lh_core::{
    argv::{Argv, InputMode, Shell},
    model::{Dialect, Effort, Wire},
    record::{Frame, Settings},
    status::{Phase, Status},
    usage::UsageTotal,
    value::{Id, Kind as ValueKind, Load, Ref},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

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

    /// A page whose hot mirrors share `pool_bytes`.
    fn with_pool_bytes(pool_bytes: usize) -> Self {
        Self {
            engine: Engine::with_pool_bytes(pool_bytes),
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

/// What the status slot says of one answer's exchange, or nothing where it
/// says nothing.
fn notice_of(answer: &Value) -> &str {
    answer["state"]["notice"]["text"]
        .as_str()
        .unwrap_or_default()
}

/// How that notice reads: `info` or `problem`, or nothing where none stands.
fn severity_of(answer: &Value) -> &str {
    answer["state"]["notice"]["severity"]
        .as_str()
        .unwrap_or_default()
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
        attended: true,
        archived: false,
        name: None,
        opening: None,
        profile: "default".into(),
        model: "m".into(),
        turns: 0,
        usage: UsageTotal::default(),
        context_tokens: None,
        context_used: None,
        active_ms: Wall::from_millis(0),
        phase: None,
        call: None,
        ended: None,
        seen: None,
        fault: None,
    }
}

fn hello() -> Down {
    Down::Hello {
        version: VERSION,
        config: None,
    }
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

fn event(session: &str, event: Event) -> Down {
    Down::Event {
        session: session.into(),
        event,
    }
}

/// The three records every log opens with, as `open::configured` writes them:
/// what the session is, what its requests carry, and what it is set to.
/// Nothing of them draws a block.
fn opening() -> Vec<Record> {
    vec![
        session_header(),
        Record::Frame(Frame {
            endpoint: "http://127.0.0.1:1/v1/chat/completions".into(),
            wire: Wire::ChatCompletions,
            dialect: Dialect::default(),
            model: "fixture".into(),
            max_tokens: None,
            instructions: String::new(),
            tools: Vec::new(),
            extra_body: None,
            cache_ttl: None,
        }),
        Record::Settings(Settings {
            name: None,
            profile: "fixture".into(),
            effort: None,
            shells: None,
            model: None,
            off: BTreeMap::new(),
            agent_descriptions: BTreeMap::new(),
            agent_model: None,
            agent_effort: None,
            agent_max: None,
        }),
    ]
}

/// The head of [`SESSION`], whose window begins the log.
fn head(glance: Glance, status: Option<Status>) -> Down {
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status,
        runtime: lh_client::protocol::Runtime {
            can_warm: Some(false),
            moving_shells: Some(Vec::new()),
            ..Default::default()
        },
        catchup: Vec::new(),
    };

    event(SESSION, head)
}

fn record(seq: Seq, record: Record) -> Down {
    record_in(SESSION, seq, record)
}

fn record_in(session: &str, seq: Seq, record: Record) -> Down {
    let record = Arc::new(record);

    event(session, Event::Record { seq, record })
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
    let status = Some(status_of(phase));
    let runtime = Default::default();

    event(SESSION, Event::Status { status, runtime })
}

fn status_of(phase: Phase) -> Status {
    Status {
        run: 0,
        phase,
        phase_elapsed_ms: 0,
        turn_started_unix_ms: Wall::from_millis(0),
        turn_elapsed_ms: 0,
        attempt: 0,
        retry: None,
        call: None,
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

/// One shell of the session shown: its tool's name, what its commands run
/// through, and the directory they run in.
fn shell(name: &str, directory: &str) -> Shell {
    Shell {
        name: name.into(),
        launcher: Argv::read("/bin/sh\n-c").expect("a shell reads its argument"),
        cwd: Some(directory.into()),
        input: InputMode::Arg,
        env: BTreeMap::new(),
    }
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
        at_ms: Wall::from_millis(0),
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

/// A page that follows [`SESSION`] from `glance`: its answer.
fn reach_head(page: &mut Page, glance: Glance, status: Option<Status>) -> Value {
    reach_online(page);
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head(glance, status))
}

/// The palette's command `name`, run with `arg`.
fn run(page: &mut Page, name: &str, arg: Option<&str>) -> Value {
    page.act(json!({"type": "run", "name": name, "arg": arg}))
}

/// The heavy sections an answer carries, in the order they are listed.
fn sections(answer: &Value) -> Vec<&'static str> {
    let heavy = ["sessions", "known", "blocks", "profiles"];

    heavy
        .into_iter()
        .filter(|section| answer["state"].get(section).is_some())
        .collect()
}

/// A page that follows [`SESSION`], with the log's first record read back
/// (the window begins the log, so nothing is asked for unasked), then
/// `records` from 1 on.
fn page(records: impl IntoIterator<Item = Record>) -> Page {
    let mut page = among(&[]);

    for (seq, said) in (1..).zip(records) {
        page.down(&record(seq, said));
    }
    page
}

/// The same, with other sessions in the list the page may choose instead.
fn among(others: &[&str]) -> Page {
    let mut page = Page::new();
    reach_online_among(&mut page, others);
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
    page
}

/// A page that has greeted the owner and has the list.
fn online() -> Page {
    let mut page = Page::new();
    reach_online(&mut page);
    page
}

/// One action of the page's, exactly as the page writes it: the bytes a
/// browser sends.
fn raw(page: &mut Page, action: &str) -> Value {
    let mut framed = b"!".to_vec();
    framed.extend_from_slice(action.as_bytes());

    page.exchange(&framed).expect("an action is taken")
}

/// The owner asks whether `call` may run in `session`.
fn asked_in(session: &str, call: &str, command: &str) -> Down {
    let call =
        lh_core::conversation::Call::shell(call.into(), json!({"command": command}).to_string());

    Down::Asked {
        session: session.into(),
        asked: Some(lh_client::protocol::Asked {
            call,
            why: "the rule asks".into(),
            loads: Vec::new(),
        }),
    }
}

/// A prompt the person wrote, as the log records it.
fn told(text: &str) -> Record {
    record_of(json!({
        "type": "message",
        "message": {"role": "user", "content": text},
    }))
}

/// A page that follows [`SESSION`] and has `children` beneath it in the
/// list, each of them asking about one call.
fn asking_beneath(children: &[&str]) -> (Page, Vec<String>) {
    let mut page = among(&["other"]);
    let leaves: Vec<String> = children
        .iter()
        .map(|name| format!("{SESSION}/{name}"))
        .collect();
    let mut list = vec![brief(SESSION), brief("other")];

    list.extend(leaves.iter().map(|id| brief(id)));
    page.down(&record(1, started(1)));
    page.down(&briefs(list));
    page.down(&status(Phase::Agents));

    for (at, leaf) in leaves.iter().enumerate() {
        page.down(&asked_in(leaf, &format!("c{at}"), "echo"));
    }

    (page, leaves)
}

/// The token of the question one answer carries.
fn question_token(answer: &Value) -> String {
    answer["state"]["question"]["token"]
        .as_str()
        .expect("a token")
        .to_owned()
}

/// Steps the approval queue beneath [`SESSION`] one way, with the token of
/// the question the page holds now.
fn stepped(page: &mut Page, way: &str, token: &str) -> Value {
    let action = json!({
        "type": "review",
        "session": SESSION,
        "token": token,
        "way": way,
    });
    let action = action.to_string();

    raw(page, &action)
}

#[test]
fn only_an_accepted_record_names_the_successors_of_live_blocks() {
    use lh_client::protocol::Delta;

    let mut page = page([started(1)]);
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
    page.down(&live(Delta::Call(None)));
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
fn a_thought_says_its_head_is_being_written_until_its_first_line_ends() {
    use lh_client::protocol::Delta;

    let mut page = page([started(1)]);
    page.down(&status(Phase::Thinking));
    let live = |delta| Down::Event {
        session: SESSION.into(),
        event: Event::Live(Live::Delta(delta)),
    };
    let thought = |answer: &Value| {
        blocks(answer)
            .into_iter()
            .find(|block| block["kind"] == json!("thought"))
            .expect("a thought")
    };

    // The page can't see where a line ends in the words it is given, so the
    // hold the light is under is told plainly: while the words are still
    // coming and their first line is open.
    let answer = page.down(&live(Delta::Reasoning("think".into())));
    assert_eq!(thought(&answer)["writing"], json!(true));

    let answer = page.down(&live(Delta::Reasoning("ing".into())));
    assert_eq!(thought(&answer)["writing"], json!(true));

    // A newline ends the first line of them, and with it the hold. The flag
    // is only sent when it holds, which is the page's default anyway.
    let answer = page.down(&live(Delta::Reasoning("\nmore".into())));
    let ended = thought(&answer);
    assert_eq!(ended["text"], json!("thinking\nmore"));
    assert_eq!(ended.get("writing"), None, "the words are no longer open");

    // A block that says nothing of its own is never held.
    let answer = page.down(&live(Delta::Text("Answer".into())));
    let answer_block = blocks(&answer)
        .into_iter()
        .find(|block| block["kind"] == json!("answer"))
        .expect("an answer");
    assert_eq!(answer_block.get("writing"), None);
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

    // A session is called by its first prompt, before it is named.
    let prompted = Brief {
        opening: Some("fix the retry loop".into()),
        ..brief(SESSION)
    };
    let answer = page.down(&briefs(vec![prompted]));
    assert_eq!(answer["state"]["sessions"][0]["name"], "fix the retry loop");
    // And the page is told how it begins beside what it is called: which of
    // the two a row shows is the page's setting, not the runtime's.
    assert_eq!(
        answer["state"]["sessions"][0]["opening"],
        "fix the retry loop"
    );
    assert_eq!(answer["state"]["sessions"][0]["id"], SESSION);
}

/// What a page is given of a message is its words: the whitespace at either
/// end of one is no line of the page's, what lies between them stands as the
/// log wrote it, and a message of nothing but whitespace reads as an empty
/// one. The terminal reads the same lines, so the two cannot part here.
#[test]
fn a_page_is_given_a_message_with_no_whitespace_at_either_end() {
    let mut page = page([started(1)]);

    let answer = page.down(&record(2, said("\n\none  \n\n  two\n\n")));
    let reply = blocks(&answer)
        .into_iter()
        .find(|block| block["id"] == "2:text")
        .expect("the reply");
    assert_eq!(reply["text"], "one  \n\n  two");

    let answer = page.down(&record(3, told("\n\n  a prompt  \n\n")));
    let prompt = blocks(&answer)
        .into_iter()
        .find(|block| block["id"] == "3:user")
        .expect("the prompt");
    assert_eq!(prompt["text"], "a prompt");

    let answer = page.down(&record(4, said("   \n\t\n ")));
    let blank = blocks(&answer)
        .into_iter()
        .find(|block| block["id"] == "4:text")
        .expect("the reply");
    assert_eq!(blank["text"], "", "a message of whitespace is an empty one");
}

#[test]
fn a_listed_session_states_its_detail_beside_its_state_not_only_inside_it() {
    // The palette words the state in its `now` column and what it is about in
    // `about`: a session that failed carries the error there alone, and
    // `summary` keeps both for whatever prints the line whole.
    let failed = Brief {
        fault: Some("HttpStatus(500)".into()),
        ..brief(SESSION)
    };
    let asked = Brief {
        phase: Some(Phase::Approval),
        call: Some("rm -rf /tmp/lh-nothing-here".into()),
        ..brief("other")
    };
    let mut page = Page::new();

    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    let answer = page.down(&briefs(vec![failed, asked]));
    let rows = answer["state"]["sessions"].as_array().unwrap();
    let row = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap().clone();

    let failed = row(SESSION);
    assert_eq!(failed["attention"], "failed");
    assert_eq!(failed["summary"], "failed · HttpStatus(500)");
    assert_eq!(failed["detail"], "HttpStatus(500)");

    let asked = row("other");
    assert_eq!(asked["attention"], "asking");
    assert_eq!(asked["summary"], "asks you · rm -rf /tmp/lh-nothing-here");
    assert_eq!(asked["detail"], "rm -rf /tmp/lh-nothing-here");
}

#[test]
fn a_page_that_speaks_another_version_is_not_sent_anything_more() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));

    let answer = page.down(&Down::Hello {
        version: VERSION + 1,
        config: None,
    });

    assert_eq!(answer["state"]["connection"], "incompatible");
    assert_eq!(
        answer["reconnect"],
        json!(false),
        "a page does not try again"
    );
    assert!(!notice_of(&answer).is_empty());
}

#[test]
fn a_created_draft_opens_before_it_is_saved_in_the_roster() {
    let mut page = online();

    let answer = page.act(json!({"type": "create"}));
    let create = sent(&answer, "create");
    assert_eq!(create.len(), 1);
    assert_eq!(create[0]["profile"], "", "the owner's default");
    assert_eq!(create[0]["directory"], "", "the owner's home");
    assert_eq!(create[0]["auto"], json!(false));
    assert_eq!(answer["state"]["creating"], json!(true));
    let tag = create[0]["tag"].as_u64().expect("a tag");

    // A second ask while one is being made is not sent.
    let answer = page.act(json!({"type": "create"}));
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

/// A page with nothing open types its first prompt: the session it makes
/// takes the draft written for it, and then the prompt, before it has a
/// record. The roster is no help here — a session with no record is no row
/// until its brief is read — so nothing of the draft may wait on it.
#[test]
fn a_session_a_page_just_made_takes_the_draft_written_for_it_and_the_prompt() {
    let mut page = online();
    let answer = page.act(json!({"type": "create"}));
    let tag = sent(&answer, "create")[0]["tag"].as_u64().expect("a tag");

    let answer = page.down(&Down::Created {
        tag,
        session: "made".into(),
    });
    assert_eq!(answer["state"]["selected"], "made");

    // The draft written with no session is that session's, saved from the
    // empty draft the owner holds of a session with none.
    let answer = page.act(json!({
        "type": "draft",
        "session": "made",
        "text": "A single handheld prompt",
        "caret": 24,
        "from": 0,
    }));
    let draft = sent(&answer, "draft");
    assert_eq!(draft.len(), 1);
    assert_eq!(draft[0]["session"], "made");
    assert_eq!(draft[0]["from"], 0, "the empty draft it is written from");

    // The session is made, and has no record: it is not a row of the roster,
    // and it takes the prompt all the same.
    let answer = page.down(&head_of("made", 1));
    assert_eq!(answer["state"]["ready"], json!(true));
    let answer = page.act(json!({
        "type": "send",
        "session": "made",
        "text": "A single handheld prompt",
    }));
    let prompt = sent(&answer, "prompt");
    assert_eq!(prompt.len(), 1);
    assert_eq!(prompt[0]["session"], "made");
    assert_eq!(prompt[0]["text"], "A single handheld prompt");
    assert_eq!(answer["submitted"], json!(true), "the draft went with it");
}

#[test]
fn a_prompt_is_one_line_under_one_key_and_the_record_that_takes_it_settles_it() {
    let mut page = page([]);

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
    assert!(!notice_of(&answer).is_empty());

    // The session's own record takes it.
    let answer = page.down(&record(1, input(CLIENT, 1, "hello")));
    assert_eq!(answer["state"]["pending"], Value::Null);
}

#[test]
fn a_loss_before_the_owner_took_the_prompt_keeps_it_and_sends_it_again_under_its_key() {
    let mut page = page([]);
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
fn a_prompt_whose_outcome_cannot_be_told_is_kept_and_sent_again_by_hand() {
    let mut page = page([]);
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

    // The session took the key before: it answers the replay with Done.
    let tag = prompt[0]["tag"].as_u64().unwrap();
    let answer = page.down(&Down::Done { tag });
    assert_eq!(answer["state"]["pending"], Value::Null);
}

#[test]
fn a_refused_summary_is_said_in_the_words_the_terminal_uses() {
    let mut page = page([]);

    reach_head(&mut page, Glance::default(), None);
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: None,
            runtime: lh_client::protocol::Runtime {
                can_compact: true,
                ..Default::default()
            },
        },
    });

    // The palette's `compact`, refused because the reply's call has no result
    // yet: the page says what the terminal says about it.
    let answer = run(&mut page, "compact", None);
    let tag = sent(&answer, "compact")[0]["tag"].as_u64().unwrap();
    let answer = page.down(&Down::Failed {
        tag,
        error: lh_client::protocol::WireError::from(&lh_core::Error::new("CallsPending")),
    });

    assert_eq!(
        notice_of(&answer),
        json!("not done: a call is still to come: send to go on")
    );
}

#[test]
fn a_refused_prompt_comes_back_with_its_text_and_is_no_longer_in_the_air() {
    let mut page = page([]);
    let sent_answer = page.act(json!({"type": "send", "session": SESSION, "text": "all of it"}));
    let prompt_tag = sent(&sent_answer, "prompt")[0]["tag"].as_u64().unwrap();

    for wrong_tag in [prompt_tag + 1, 999] {
        let answer = page.down(&Down::Failed {
            tag: wrong_tag,
            error: lh_client::protocol::WireError::from(&lh_core::Error::new("NotOurs")),
        });
        assert_eq!(answer["refused"], Value::Null);
        assert_eq!(answer["state"]["pending"]["session"], SESSION);
    }

    let answer = page.down(&Down::Failed {
        tag: prompt_tag,
        error: lh_client::protocol::WireError::from(&lh_core::Error::new("PromptTooLong")),
    });

    assert_eq!(answer["refused"]["session"], SESSION);
    assert_eq!(answer["refused"]["text"], "all of it");
    assert_eq!(answer["state"]["pending"], Value::Null);
    assert!(notice_of(&answer).starts_with("not sent"));
}

/// A call of `name` with the arguments `arguments`, as the model wrote them.
fn called_with(id: &str, name: &str, arguments: &str) -> Record {
    record_of(json!({
        "type": "message",
        "message": {
            "role": "assistant",
            "tool_calls": [{
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments},
            }],
        },
    }))
}

/// An approval says what the call would do in the words the terminal asks
/// in: the command whole, and what it asks beside that on its own line. A
/// call no tool can read keeps its arguments as written.
#[test]
fn an_approval_shows_the_command_and_not_its_arguments() {
    let cases = [
        (
            "shell",
            r#"{"command":"cargo test\n  -p lh","store":"out","timeout":90}"#,
            "cargo test\n  -p lh",
            r#" → "out" · timeout 1m30s"#,
        ),
        ("shell", r#"{"command":7}"#, r#"{"command":7}"#, ""),
        // A call that asks what a tool takes says so here too.
        (
            "mcp",
            r#"{"server":"docs","tool":"find","schema":true}"#,
            "docs find",
            " · schema",
        ),
    ];

    for (name, arguments, call, asks) in cases {
        let mut page = page([started(1)]);
        page.down(&record(2, called_with("c1", name, arguments)));
        page.down(&status(Phase::Approval));

        let answer = page.down(&asked("c1"));
        let question = &answer["state"]["question"];
        assert_eq!(question["tool"], name);
        assert_eq!(question["call"], call, "{arguments}");
        assert_eq!(question["asks"], asks, "{arguments}");
        assert!(question.get("arguments").is_none());
    }
}

#[test]
fn an_approval_is_answered_once_and_a_control_from_before_is_no_consent() {
    let mut page = page([started(1)]);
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
    assert_eq!(question["call"], "ls -la");
    assert_eq!(question["asks"], "");
    assert_eq!(
        question["loads"].as_str().expect("loads"),
        "stdin ← README.md · 42 bytes · text/markdown · 3 lines"
    );

    // A control drawn before this one, or on another connection, is not it.
    let answer =
        page.act(json!({"type": "answer", "session": SESSION, "token": "0", "allow": true}));
    assert_eq!(sent(&answer, "answer").len(), 0);
    assert!(notice_of(&answer).contains("out of date"));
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
    reach_online(&mut page);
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
    let mut page = page([started(1)]);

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
    assert!(!notice_of(&answer).is_empty());

    let answer = page.act(json!({"type": "stop", "session": SESSION, "token": token}));
    assert_eq!(sent(&answer, "stop").len(), 1);
}

#[test]
fn the_page_says_when_nothing_typed_would_go_on() {
    let mut page = page([]);

    // A session with nothing to go on with.
    let answer = page.down(&record(1, started(1)));
    assert_eq!(answer["state"]["can_continue"], json!(null));

    // One the owner would take a turn to go on with: nothing typed is the way
    // to say it, and there is no `continue` act of its own.
    page.down(&record(2, ended(1, "cancelled")));
    let answer = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: None,
            runtime: lh_client::protocol::Runtime {
                can_continue: true,
                ..Default::default()
            },
        },
    });
    assert_eq!(answer["state"]["can_continue"], json!(true));
    assert!(answer["state"].get("continue_token").is_none());
}

#[test]
fn a_page_that_lags_the_owner_offers_to_go_on_as_the_terminal_does() {
    let mut page = page([]);

    // The owner said it would take a turn to go on with, and a status of a
    // turn it runs came in the same breath. The terminal asks the owner's own
    // verdict and nothing else, so the page does too: a go-on it cannot take
    // is the owner's to refuse, and the page is told why.
    let answer = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: Some(status_of(Phase::Thinking)),
            runtime: lh_client::protocol::Runtime {
                can_continue: true,
                ..Default::default()
            },
        },
    });

    assert_eq!(answer["state"]["can_continue"], json!(true));
    let answer = page.act(json!({"type": "send", "session": SESSION, "text": ""}));
    let continued = sent(&answer, "continue");
    assert_eq!(continued.len(), 1);
    let tag = continued[0]["tag"].as_u64().expect("a tag");
    let refused = page.down(&Down::Failed {
        tag,
        error: lh_client::protocol::WireError::from(&lh_core::Error::new("Busy")),
    });
    assert!(
        notice_of(&refused).starts_with("not done"),
        "the owner's refusal is the page's to say"
    );
}

#[test]
fn an_empty_send_goes_on_where_the_session_waits_on_the_model() {
    let mut page = page([]);

    page.down(&record(1, started(1)));
    page.down(&record(2, ended(1, "failed")));

    // Nothing written, and the owner would take a turn to go on with: the
    // send is that turn.
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: None,
            runtime: lh_client::protocol::Runtime {
                can_continue: true,
                ..Default::default()
            },
        },
    });

    let answer = page.act(json!({"type": "send", "session": SESSION, "text": ""}));
    assert_eq!(sent(&answer, "continue").len(), 1);
    assert_eq!(sent(&answer, "prompt").len(), 0);

    // A session that waits on nothing is told there is nothing to send.
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: None,
            runtime: lh_client::protocol::Runtime::default(),
        },
    });

    let answer = page.act(json!({"type": "send", "session": SESSION, "text": ""}));
    assert_eq!(sent(&answer, "continue").len(), 0);
    assert_eq!(notice_of(&answer), json!("not sent: nothing was written"));
}

#[test]
fn going_on_waits_for_the_prompt_in_flight() {
    let mut page = page([]);

    page.down(&record(1, started(1)));
    page.down(&record(2, ended(1, "failed")));
    page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: None,
            runtime: lh_client::protocol::Runtime {
                can_continue: true,
                ..Default::default()
            },
        },
    });

    // A prompt of this page's is unresolved: an empty send is no way to go on
    // until whatever became of it is said.
    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "again"}));
    assert_eq!(sent(&answer, "prompt").len(), 1);
    assert_eq!(answer["state"]["can_continue"], json!(null));
}

#[test]
fn a_page_for_a_session_no_longer_shown_changes_nothing() {
    let mut page = Page::new();
    reach_online_among(&mut page, &["other"]);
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
fn a_session_that_has_opened_and_said_nothing_is_blank() {
    let (_, answer) = opened();

    assert_eq!(answer["state"]["ready"], json!(true));
    assert_eq!(
        answer["state"]["blank"],
        json!(true),
        "the window begins where the log does, and no turn has begun"
    );
    assert_eq!(blocks(&answer).len(), 0, "and nothing of it is drawn");
}

#[test]
fn a_head_whose_records_are_still_to_come_is_no_blank_session() {
    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));

    // The head arrives with its records behind it, and a first head carries
    // none of them: the window begins past the log's own first record, so
    // nothing is drawn and nothing is said of it either.
    let answer = page.down(&head_of(SESSION, 3));

    assert_eq!(answer["state"]["ready"], json!(true));
    assert_eq!(
        answer["state"]["blank"],
        json!(false),
        "there are records before the window"
    );
    assert_eq!(blocks(&answer).len(), 0);
}

#[test]
fn a_window_that_begins_mid_log_is_no_blank_session() {
    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head_of(SESSION, 9));

    let answer = page.down(&page_of(SESSION, 1, 6, vec![started(4)]));

    assert_eq!(
        answer["state"]["blank"],
        json!(false),
        "six records of it are behind the window"
    );
    assert_eq!(blocks(&answer).len(), 0, "a turn beginning draws no block");
}

#[test]
fn a_session_that_says_something_is_no_blank_session() {
    let (mut page, _) = opened();

    // A prompt, the turn it begins, and the message that is the person's: the
    // records a session that has been spoken to holds.
    page.down(&record(
        3,
        Record::Input(accepted(CLIENT, 1, "the first thing")),
    ));
    page.down(&record(4, started(1)));
    let answer = page.down(&record(
        5,
        record_of(json!({
            "type": "message",
            "input": 1,
            "message": {"role": "user", "content": "the first thing"},
        })),
    ));

    assert_eq!(answer["state"]["blank"], json!(false));
    assert!(!blocks(&answer).is_empty(), "and what was said is drawn");
}

#[test]
fn a_log_gone_back_before_its_first_turn_is_no_blank_session() {
    let (mut page, _) = opened();

    page.down(&record(
        3,
        Record::Input(accepted(CLIENT, 1, "the first thing")),
    ));
    page.down(&record(4, started(1)));
    page.down(&record(
        5,
        record_of(json!({
            "type": "message",
            "input": 1,
            "message": {"role": "user", "content": "the first thing"},
        })),
    ));

    // Back to before it: nothing of the turn is drawn, and the log holds it
    // all the same, so the mark is not this session's.
    let answer = page.down(&record(6, record_of(json!({"type": "rewind", "to": 3}))));

    assert_eq!(blocks(&answer).len(), 0, "nothing is drawn of the turn");
    assert_eq!(
        answer["state"]["blank"],
        json!(false),
        "and the log still holds what it said"
    );
}

/// A page following [`SESSION`] from the log's own beginning: the head of a
/// session whose three opening records are all it has said, and the page read
/// back from it.
fn opened() -> (Page, Value) {
    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));

    let answer = page.down(&head_of(SESSION, 3));
    let read = sent(&answer, "read").pop().expect("a page of the log");
    let tag = read["tag"].as_u64().expect("a tag");
    let before = read["before"].as_u64().expect("a before");
    let limit = read["limit"].as_u64().expect("a limit");
    let from = before.saturating_sub(limit);

    assert_eq!(from, 0, "the window begins the log");

    let answer = page.down(&page_of(SESSION, tag, from, opening()));

    (page, answer)
}

#[test]
fn a_row_that_is_not_in_the_list_is_no_session_to_follow() {
    let mut page = online();

    let answer = page.act(json!({"type": "select", "session": "gone"}));

    assert_eq!(answer["state"]["selected"], Value::Null);
    assert_eq!(sent(&answer, "subscribe").len(), 0);
    assert!(!notice_of(&answer).is_empty());
}

#[test]
fn a_session_that_leaves_the_list_is_no_longer_shown() {
    let mut page = page([]);

    let answer = page.down(&Down::Deleted {
        sessions: vec![SESSION.into()],
    });

    assert_eq!(answer["state"]["selected"], Value::Null);
    assert_eq!(answer["state"]["ready"], json!(false));
    assert_eq!(answer["state"]["sessions"], json!([]));
}

#[test]
fn a_deleted_session_takes_its_prompt_back_and_frees_the_page_to_send() {
    let mut page = among(&["other"]);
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
        notice_of(&answer).contains("may have arrived"),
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
    let mut page = page([]);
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
    assert!(notice_of(&answer).contains("deleted"));
}

#[test]
fn a_watch_snapshot_that_forgets_the_prompt_session_keeps_its_text() {
    let mut page = page([]);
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
    let mut page = among(&["second", "third"]);
    page.act(json!({"type": "send", "session": SESSION, "text": "first words"}));
    let answer = page.down(&Down::Deleted {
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
    let mut page = online();
    page.act(json!({"type": "create"}));

    let answer = page.act(json!({"type": "lost"}));
    assert_eq!(answer["state"]["creating"], json!(false));
    assert!(
        notice_of(&answer).contains("made"),
        "what is uncertain is said"
    );

    let answer = page.act(json!({"type": "connect", "client": CLIENT}));
    assert_eq!(sent(&answer, "create").len(), 0);
}

#[test]
fn the_profiles_of_the_owner_are_read_when_a_page_asks() {
    let mut page = online();

    let answer = page.act(json!({"type": "profiles"}));
    let ask = sent(&answer, "profiles");
    assert_eq!(ask.len(), 1);
    let tag = ask[0]["tag"].as_u64().expect("a tag");

    let answer = page.down(&Down::Profiles {
        tag,
        profiles: vec![Offer::named("default"), Offer::named("fast")],
    });
    assert_eq!(answer["state"]["profiles"], json!(["default", "fast"]));
}

#[test]
fn the_end_of_a_turn_is_seen_only_after_a_second_in_sight() {
    let mut page = page([started(1)]);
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
    let mut page = page([started(1)]);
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
    let mut page = page([]);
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
    let mut page = page([]);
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
    assert!(notice_of(&answer).contains("window's limit"));
}

#[test]
fn a_window_past_its_bound_keeps_its_records_and_stops_reading_back() {
    let mut page = page([started(1)]);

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
    let mut page = page([]);
    let sent = page.act(json!({"type": "send", "session": SESSION, "text": "held"}));
    assert!(sent["submitted"].as_bool().unwrap());

    let answer = page.exchange(br#"+{"type":"new_event"}"#).unwrap();
    assert_eq!(answer["up"], json!([]));
    assert_eq!(answer["state"]["connection"], "online");
    assert_eq!(answer["state"]["selected"], SESSION);
    assert!(notice_of(&answer).contains("could not read"));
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
    let mut page = page([]);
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
    let mut page = page([started(1)]);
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

/// A page shows the words the terminal does, and a call that asks a tool
/// for its schema says so in them: no script of the page adds a word.
#[test]
fn a_page_shows_a_call_that_asks_for_a_schema() {
    let mut page = page([started(1)]);
    page.down(&record(
        2,
        called_with(
            "c1",
            "mcp",
            r#"{"server":"docs","tool":"find","schema":true}"#,
        ),
    ));
    let answer = page.down(&record(
        3,
        record_of(json!({"type": "message", "message": {
            "role": "tool",
            "tool_call_id": "c1",
            "content": "what the tool takes",
            "result": {"status": "exited", "exit_code": 0},
        }})),
    ));

    let call = block(&answer, "2:call0");
    assert_eq!(call["head"], "docs find · schema");
    assert_eq!(
        call["text"],
        "request · docs find · schema\nwhat the tool takes"
    );
}

/// A page's summary is one row as the terminal's is: a command longer than
/// the row is read whole under the head that clipped it.
#[test]
fn a_page_reads_a_clipped_request_whole_under_its_head() {
    let command = format!("printf '{}'", "past-the-one-row-a-page-keeps-".repeat(8));
    let mut page = page([started(1)]);
    page.down(&record(
        2,
        called_with("a", "shell", &json!({"command": command}).to_string()),
    ));
    let answer = page.down(&record(
        3,
        record_of(json!({"type": "message", "message": {
            "role": "tool",
            "tool_call_id": "a",
            "content": "model saw this",
            "result": {"status": "exited", "exit_code": 0},
        }})),
    ));

    let call = block(&answer, "2:call0");
    let head = call["head"].as_str().expect("a head");

    // The head is the one row, clipped where it ends, and nothing of the
    // command is left out of what stands under it.
    assert!(head.len() < command.len(), "{head:?}");
    assert_eq!(call["text"], format!("request · {command}\nmodel saw this"));
    // The page is told the detail carries it, rather than reading the words.
    assert_eq!(call["carried"], json!(true));
}

/// A call the row holds whole says so by saying nothing: the page is not told
/// its detail carries a request it does not.
#[test]
fn a_page_is_not_told_a_short_calls_detail_carries_its_request() {
    let mut page = page([started(1)]);
    page.down(&record(
        2,
        called_with("a", "shell", r#"{"command":"ls -l"}"#),
    ));
    let answer = page.down(&record(
        3,
        record_of(json!({"type": "message", "message": {
            "role": "tool",
            "tool_call_id": "a",
            "content": "model saw this",
            "result": {"status": "exited", "exit_code": 0},
        }})),
    ));

    let call = block(&answer, "2:call0");

    assert_eq!(call["head"], "ls -l");
    assert_eq!(call["text"], "model saw this");
    assert!(call.get("carried").is_none(), "{call}");
}

/// How a block went is a fact of the log, not of its words: a call that
/// ended other than cleanly and the turn it ended are faults, and a call
/// the owner says waits for the person is an ask. Neither is read off the
/// text a page shows.
#[test]
fn a_block_says_how_it_went_apart_from_its_words() {
    let mut page = page([started(1)]);
    page.down(&record(2, called("a")));
    let answer = page.down(&record(
        3,
        record_of(json!({"type": "message", "message": {
            "role": "tool",
            "tool_call_id": "a",
            "content": "ls: cannot access 'x'",
            "result": {"status": "exited", "exit_code": 2},
        }})),
    ));
    assert_eq!(block(&answer, "2:call0")["tone"], "fault");

    // The turn's own line says where the turn ended, whatever its words
    // and their colour were.
    let answer = page.down(&record(4, ended(1, "failed")));
    assert_eq!(block(&answer, "footer:1:turn")["tone"], "fault");
}

/// A call the owner says waits for the person is an ask, where the call's
/// own words say nothing of it yet.
#[test]
fn a_call_waiting_for_the_person_says_ask() {
    let mut page = page([started(1)]);
    page.down(&record(2, called("c1")));
    let answer = page.down(&asked("c1"));
    assert_eq!(block(&answer, "2:call0")["tone"], "ask");
}

/// A block that says nothing of how it went carries no tone at all, so a
/// page's mark is there only where the log says one is due.
#[test]
fn a_block_that_went_well_carries_no_tone() {
    let mut page = page([started(1)]);
    page.down(&record(2, called("a")));
    let answer = page.down(&record(
        3,
        record_of(json!({"type": "message", "message": {
            "role": "tool",
            "tool_call_id": "a",
            "content": "fine",
            "result": {"status": "exited", "exit_code": 0},
        }})),
    ));
    assert!(block(&answer, "2:call0").get("tone").is_none());

    let answer = page.down(&record(4, done(1)));
    assert!(block(&answer, "footer:1:turn").get("tone").is_none());
}

#[test]
fn a_list_of_work_states_what_it_holds_where_the_page_shows_it_unfolded() {
    let mut page = page([started(1)]);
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
    let mut page = page([started(1)]);
    page.down(&record(2, said("done")));
    let answer = page.down(&record(3, done(1)));

    let footer = block(&answer, "footer:1:turn");
    assert_eq!(footer["kind"], "footer");
    assert_eq!(footer["head"], "0s · 00:00");
    assert_eq!(
        footer["text"],
        "ended · 1970-01-01 00:00\n0 in · 0 out · 0 cached"
    );

    // What a rewind left behind is not drawn: going back to record 0 leaves
    // no block of the turn, and no group said of it.
    let answer = page.down(&record(4, record_of(json!({"type": "rewind", "to": 0}))));
    assert_eq!(answer["state"]["blocks"], json!([]), "{}", answer["state"]);
}

#[test]
fn a_call_waiting_on_its_tool_claims_no_spawn_and_says_what_the_gate_allowed() {
    let mut page = page([]);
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

/// A call sending work to a child is work still going: a page draws the same
/// light across it as across any other.
#[test]
fn a_call_on_a_child_moves_like_any_other() {
    let mut waiting = page([]);
    waiting.down(&status(Phase::Tool));
    waiting.down(&record(1, started(1)));
    waiting.down(&record(
        2,
        called_with(
            "a",
            "agent",
            r#"{"action":"send","name":"review","prompt":"look"}"#,
        ),
    ));
    let answer = waiting.down(&record(
        3,
        record_of(json!({"type": "policy", "tool_call_id": "a", "decision": "allow"})),
    ));

    let call = block(&answer, "2:call0");
    assert_eq!(call["head"], "review: look");
    assert_eq!(call["active"], true);

    // Its result is here: nothing of it is still coming, and the page is told
    // nothing of a mark rather than a mark of no motion.
    let answer = waiting.down(&record(
        4,
        record_of(json!({"type": "message", "message": {
            "role": "tool",
            "tool_call_id": "a",
            "content": "model saw this",
            "result": {"status": "exited", "exit_code": 0, "elapsed_ms": 10},
        }})),
    ));
    assert_eq!(block(&answer, "2:call0")["active"], serde_json::Value::Null);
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
    let mut page = page([started(1)]);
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
    let mut page = page([]);
    let media = lh_core::media::Media::new(
        lh_core::media::Kind::Png,
        4096,
        Some((1600, 900)),
        lh_core::value::Id::try_from("a".repeat(64)).unwrap(),
    )
    .unwrap()
    .named("chart.png".into())
    .unwrap();
    let user = lh_core::conversation::User {
        content: "look".into(),
        files: vec![media],
        own: None,
    };

    page.down(&record(
        1,
        Record::Started {
            turn: 1,
            at_ms: Wall::from_millis(0),
        },
    ));
    let answer = page.down(&record(
        2,
        Record::Message {
            message: Box::new(user.into()),
            input: None,
            completions: Vec::new(),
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
fn offline_phase_renders_distinct_from_retrying() {
    let mut page = page([]);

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
        page.down(&record_in(id, 0, started(1)));
        page.down(&record_in(id, 1, said(&format!("hello {id}"))));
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
fn the_pooled_window_bytes_evict_an_inactive_mirror_or_trim_one_with_a_prompt() {
    for pending in [false, true] {
        let mut page = Page::with_pool_bytes(1_200);
        reach_online_among(&mut page, &["s2"]);
        page.act(json!({"type": "select", "session": SESSION}));
        page.down(&head_of(SESSION, 0));
        page.down(&record(0, said(&"a".repeat(500))));
        if pending {
            page.act(json!({"type": "send", "session": SESSION, "text": "hold me"}));
        }

        // Past the pool: the inactive mirror gives way, unless a prompt holds it.
        page.act(json!({"type": "select", "session": "s2"}));
        page.down(&head_of("s2", 0));
        let answer = page.down(&record_in("s2", 0, said(&"b".repeat(800))));

        let leaves: Vec<_> = sent(&answer, "leave")
            .iter()
            .map(|leave| leave["session"].clone())
            .collect();
        let pending_in = answer["state"]["pending"]["session"].clone();
        if pending {
            assert!(leaves.is_empty());
            assert_eq!(pending_in, SESSION);
        } else {
            assert_eq!(leaves, [SESSION]);
        }
        assert_eq!(answer["state"]["partial"], json!(false));
    }
}
#[test]
fn fault_retry_and_phase_labels_are_surfaced_in_state() {
    let mut page = page([]);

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
                turn_started_unix_ms: Wall::from_millis(0),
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
        event: Event::Fault(lh_client::protocol::WireError::new(
            "DiskFull",
            "could not write session log",
            None,
        )),
    });
    assert_eq!(faulted["state"]["fault"], "could not write session log");
}

#[test]
fn calling_preview_uses_shared_statement_without_web_override() {
    let mut page = page([started(1)]);
    page.down(&status(Phase::Generating));
    let answer = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Live(lh_client::protocol::Live::Delta(
            lh_client::protocol::Delta::Call(None),
        )),
    });
    let calling = blocks(&answer)
        .into_iter()
        .find(|b| b["id"] == "calling")
        .expect("calling block");
    assert_eq!(calling["head"], "call");

    let named = page.down(&Down::Event {
        session: SESSION.into(),
        event: Event::Live(lh_client::protocol::Live::Delta(
            lh_client::protocol::Delta::Call(Some("shell".into())),
        )),
    });
    let calling = blocks(&named)
        .into_iter()
        .find(|b| b["id"] == "calling")
        .expect("named calling block");
    assert_eq!(calling["head"], "call · shell");
}

#[test]
fn lost_and_reconnect_with_multiple_hot_mirrors_and_background_pending() {
    let mut page = among(&["other"]);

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
    let mut page = among(&["other", "third"]);

    // Populate "other" and send a prompt on SESSION, then switch to "other".
    page.act(json!({"type": "send", "session": SESSION, "text": "stranded bg"}));
    page.act(json!({"type": "select", "session": "other"}));
    page.down(&head_of("other", 0));

    // SESSION is deleted while "other" is selected.
    let gone = page.down(&Down::Deleted {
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
    let mut page = among(&["other"]);

    // Queue a prompt on SESSION, then switch to "other".
    page.down(&record(1, input(CLIENT, 1, "bg prompt")));
    page.act(json!({"type": "select", "session": "other"}));
    page.down(&head_of("other", 0));

    // Out-of-order Record::Withdrawn (Gap) must NOT emit withdrawn or notice.
    let gap = page.down(&record(99, Record::Withdrawn { inputs: vec![1] }));
    assert_eq!(gap["returned"], Value::Null);
    assert_eq!(notice_of(&gap), "");

    // Re-subscribe SESSION cleanly by switching to it and back, then withdraw in-order in background.
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head_of(SESSION, 1));
    page.down(&record(1, input(CLIENT, 2, "bg prompt 2")));
    page.act(json!({"type": "select", "session": "other"}));

    let bg = page.down(&record(2, Record::Withdrawn { inputs: vec![2] }));
    assert_eq!(
        bg["returned"],
        json!({"session": SESSION, "text": "bg prompt 2", "why": "not sent"})
    );
    assert!(
        notice_of(&bg).starts_with(&format!("{SESSION}: ")),
        "background withdrawal notice must name its session: {:?}",
        notice_of(&bg)
    );
}

#[test]
fn heavy_sections_are_sent_when_they_change_and_all_on_connect() {
    let mut page = Page::new();
    let all = ["sessions", "known", "blocks", "profiles"];
    let connect = json!({"type": "connect", "client": CLIENT});

    assert_eq!(sections(&page.act(connect.clone())), all);
    assert!(sections(&page.down(&hello())).is_empty());

    let listed = page.down(&briefs(vec![brief("s1"), brief("s2")]));
    assert_eq!(sections(&listed), ["sessions", "known"]);

    let selected = page.act(json!({"type": "select", "session": "s1"}));
    assert_eq!(sections(&selected), ["sessions", "known", "blocks"]);
    assert_eq!(sections(&page.down(&head_of("s1", 0))), ["blocks"]);

    let sight = page.act(json!({"type": "sight", "now_ms": 100.0}));
    assert!(sections(&sight).is_empty());
    assert_eq!(sections(&page.act(connect)), all);
}

#[test]
fn the_meta_line_says_what_the_terminal_border_does() {
    use lh_client::protocol::Runtime;
    use lh_core::{
        model::{CacheTtl, Effort},
        usage::Usage,
    };

    let mut glance = Glance {
        profile: "dev".into(),
        model: "claude-opus".into(),
        effort: Some(Effort::High),
        measured: Usage::from_anthropic(100, 10, None, None, None),
        measured_ms: Wall::from_millis(1_000_000),
        cold_usd: Some(0.12),
        cache_ttl: Some(CacheTtl::FiveMinutes),
        ..Glance::default()
    };
    glance.usage.cost_usd = 0.42;
    glance.usage.reported = 1;
    let runtime = Runtime {
        context_used: Some(12_000),
        context_tokens: Some(200_000),
        // A plan's window, which a border says after the cache's own part.
        limits: Some(lh_core::limits::Limits {
            windows: vec![lh_core::limits::Window {
                label: "5h".into(),
                used: 0.37,
                reset_ms: None,
            }],
        }),
        pending_settings: true,
        ..Runtime::default()
    };

    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance.clone()),
        status: None,
        runtime: runtime.clone(),
        catchup: Vec::new(),
    };
    let meta = |answer: Value| answer["state"]["meta"].as_str().unwrap().to_owned();
    let line = "dev · claude-opus · high · $0.42 · 6%";
    let plan = " · 5h 37%";

    // Without the page's wall clock there is no telling the cache's warmth.
    let headed = page.down(&event(SESSION, head));
    assert_eq!(meta(headed), format!("{line} · settings pending"));

    let mut at =
        |wall_ms: u64| meta(page.act(json!({"type": "sight", "now_ms": 1.0, "wall_ms": wall_ms})));
    assert_eq!(
        at(1_060_000),
        format!("{line} · warm 4m{plan} · settings pending")
    );
    // lh's countdown is out: the page says which clock ran out, as the
    // terminal's border does.
    assert_eq!(
        at(1_500_000),
        format!("{line} · stale $0.12{plan} · settings pending")
    );

    for zoom in [" · steps", " · everything", ""] {
        let zoomed = run(&mut page, "zoom", None);
        assert!(zoomed["state"].get("blocks").is_some());
        assert_eq!(
            meta(zoomed),
            format!("{line} · stale $0.12{plan}{zoom} · settings pending")
        );
    }

    // A request that read nothing of the cache says why, and no minute of
    // the countdown says otherwise: one line, one wording, both surfaces.
    for (why, said) in [
        (lh_client::protocol::CacheOutcome::Rebuilt, "miss:new"),
        (lh_client::protocol::CacheOutcome::Lapsed, "miss:timer"),
        (lh_client::protocol::CacheOutcome::Unexplained, "miss"),
    ] {
        let mut missed = glance.clone();
        missed.cache_outcome = Some(why);
        page.down(&event(
            SESSION,
            Event::Head {
                next: 0,
                glance: Box::new(missed),
                status: None,
                runtime: runtime.clone(),
                catchup: Vec::new(),
            },
        ));

        let sight = |page: &mut Page, wall_ms: u64| {
            meta(page.act(json!({"type": "sight", "now_ms": 1.0, "wall_ms": wall_ms})))
        };
        assert_eq!(
            sight(&mut page, 1_060_000),
            format!("{line} · {said}{plan} · settings pending")
        );
        assert_eq!(
            sight(&mut page, 1_120_000),
            format!("{line} · {said}{plan} · settings pending")
        );
    }

    // Staged mid-turn compaction surfaces in meta alongside pending settings.
    let compact_runtime = Runtime {
        context_used: Some(12_000),
        context_tokens: Some(200_000),
        pending: lh_client::protocol::PendingGlance {
            compact: true,
            ..Default::default()
        },
        ..Runtime::default()
    };
    let compact_head = Event::Head {
        next: 0,
        glance: Box::new(Glance {
            profile: "dev".into(),
            model: "claude-opus".into(),
            effort: Some(Effort::High),
            ..Glance::default()
        }),
        status: None,
        runtime: compact_runtime,
        catchup: Vec::new(),
    };
    let compacted = page.down(&event(SESSION, compact_head));
    assert_eq!(
        meta(compacted),
        "dev · claude-opus · high · 6% · compacting next"
    );
}

#[test]
fn a_palette_command_runs_by_name_on_the_session_shown() {
    let mut page = online();

    let none = run(&mut page, "warm", None);
    assert!(lines(&none).is_empty());
    assert_eq!(notice_of(&none), "warm: no session is open");
    page = Page::new();

    let mut glance = Glance {
        shells: vec![shell("shell", "/home")],
        ..Glance::default()
    };
    glance.queue.push(accepted(CLIENT, 7, "queued"));
    glance.held.insert(Builtin::Mcp, vec!["slack".into()]);
    glance.off.insert(Builtin::Mcp, ["slack".to_owned()].into());
    reach_head(&mut page, glance, None);
    page.down(&record(0, started(1)));
    page.down(&record(1, told("first prompt")));

    let switch = json!({"tool": "mcp", "name": "slack", "on": true});
    let point = format!("{SESSION}:0!");
    let cases = [
        ("withdraw", None, json!({"type": "withdraw", "inputs": [7]})),
        ("compact", None, json!({"type": "compact"})),
        (
            "timeline",
            Some(&*point),
            json!({"type": "rewind", "to": 0}),
        ),
        (
            "name",
            Some("refactor"),
            json!({"type": "set", "name": "refactor"}),
        ),
        (
            "effort",
            Some("high"),
            json!({"type": "set", "effort": "high"}),
        ),
        (
            "profile",
            Some("fast"),
            json!({"type": "set", "profile": "fast"}),
        ),
        ("model", Some("big"), json!({"type": "set", "model": "big"})),
        (
            "mcp",
            Some("slack"),
            json!({"type": "set", "switch": switch}),
        ),
        (
            "shell",
            Some("/srv/my work"),
            json!({"type": "set", "shell": {"name": "shell", "words": ["/srv/my work"]}}),
        ),
        (
            "archive",
            None,
            json!({"type": "archive", "session": SESSION}),
        ),
        (
            "delete",
            Some(SESSION),
            json!({"type": "delete", "session": SESSION}),
        ),
    ];
    for (name, arg, want) in cases {
        let lines = lines(&run(&mut page, name, arg));
        assert_eq!(lines.len(), 1, "{name}");
        for (key, value) in want.as_object().unwrap() {
            assert_eq!(&lines[0][key], value, "{name}: {key}");
        }
    }

    let refused = [
        ("effort", Some("loud"), "there is no effort loud"),
        (
            "timeline",
            Some("nope"),
            "not rewound: that is no point of the session shown",
        ),
        ("edit", None, "there is no command edit"),
    ];
    for (name, arg, notice) in refused {
        let answer = run(&mut page, name, arg);
        assert!(lines(&answer).is_empty(), "{name}");
        assert_eq!(notice_of(&answer), notice);
    }
}

#[test]
fn the_clipboard_and_the_editor_are_the_terminals_and_are_not_offered() {
    let offered: Vec<(String, String)> =
        serde_json::from_slice(&crate::coordinator::commands::commands()).unwrap();
    let names: Vec<&str> = offered.iter().map(|(name, _)| name.as_str()).collect();

    assert!(!names.contains(&"copy"), "{names:?}");
    assert!(!names.contains(&"read"), "{names:?}");
    assert!(!names.contains(&"edit"), "{names:?}");
}

/// A file of a mount goes with a prompt as `@name` in the draft: the page's
/// palette lists no command that picks one.
#[test]
fn the_palette_lists_no_load_command() {
    let offered: Vec<(String, String)> =
        serde_json::from_slice(&crate::coordinator::commands::commands()).unwrap();

    assert!(
        !offered.iter().any(|(name, _)| name == "load"),
        "{offered:?}"
    );
}

#[test]
fn every_offered_command_does_something_when_given_nothing() {
    let offered: Vec<(String, String)> =
        serde_json::from_slice(&crate::coordinator::commands::commands()).unwrap();

    for (name, _) in offered {
        let mut page = Page::new();
        reach_head(&mut page, Glance::default(), None);
        let answer = run(&mut page, &name, None);

        let told = !notice_of(&answer).is_empty() || answer.get("ask").is_some();
        let moved = answer["state"]["selected"] != SESSION;
        assert!(told || moved || !lines(&answer).is_empty(), "{name}");
    }
}

#[test]
fn a_command_that_needs_something_asks_for_it() {
    let mut glance = Glance {
        name: Some("old".into()),
        ..Glance::default()
    };
    let held = (0..300).map(|at| format!("s{at}"));
    let held = ["slack".to_owned()].into_iter().chain(held);
    glance.held.insert(Builtin::Mcp, held.collect());
    glance.off.insert(Builtin::Mcp, ["slack".to_owned()].into());
    let prompt = record_of(json!({
        "type": "message",
        "message": {"role": "user", "content": "first prompt\nand more"},
    }));

    let mut page = Page::new();
    reach_head(&mut page, glance, None);
    page.down(&record(0, started(1)));
    page.down(&record(1, prompt));
    let mut ask = |name: &str, arg| run(&mut page, name, arg)["ask"].clone();

    let name = json!({"name": "name", "text": "old", "choices": []});
    assert_eq!(ask("name", None), name);
    // A command that takes nothing asks nothing.
    assert_eq!(ask("compact", None), Value::Null);
    assert_eq!(ask("effort", None)["choices"][5], json!(["high", "high"]));
    // As many choices as are kept.
    let held = ask("mcp", None)["choices"].clone();
    assert_eq!(held[0], json!(["slack · off", "slack"]));
    assert_eq!(
        held.as_array().unwrap().len(),
        crate::coordinator::CHOICES_MOST
    );
    let point = format!("{SESSION}:0");
    assert_eq!(
        ask("timeline", None)["choices"],
        json!([["first prompt", point]])
    );
    let delete = json!([[format!("delete {SESSION}"), SESSION]]);
    assert_eq!(ask("delete", None)["choices"], delete);
    drop(ask);

    // A row of the palette's own goes back at once: nothing of it is lost,
    // so nothing is asked. The mark is the word of a jump the transcript
    // confirmed, and the same jump goes either way.
    for value in [point.clone(), format!("{point}!")] {
        let rewound = run(&mut page, "timeline", Some(&value));
        assert_eq!(sent(&rewound, "rewind")[0]["to"], 0, "{value}");
        assert!(rewound["ask"].is_null(), "{value}");
    }
}

#[test]
fn the_timeline_offers_the_point_before_each_call_of_a_turn() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    page.down(&record(0, started(1)));
    page.down(&record(
        1,
        record_of(
            json!({"type": "message", "input": 1, "message": {"role": "user", "content": "go"}}),
        ),
    ));
    page.down(&record(
        2,
        record_of(json!({"type": "message", "message": {"role": "assistant", "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"ls\"}"}},
            {"id": "b", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"cargo test\"}"}},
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
    page.down(&record(5, done(1)));

    // The prompt, then the point before each call with what running it left,
    // set in under the prompt that made it. The state the conversation stands
    // at is no choice of its own.
    let choices = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    assert_eq!(
        choices,
        json!([
            ["go", format!("{SESSION}:0")],
            [
                "\u{a0}\u{a0}go › call · shell: ls · ok",
                format!("{SESSION}:2")
            ],
            [
                "\u{a0}\u{a0}go › call · shell: cargo test · exit 1",
                format!("{SESSION}:3")
            ],
        ])
    );

    // Choosing one goes back to the state before that call, at once: nothing
    // is lost by it.
    let point = format!("{SESSION}:3");
    let rewound = run(&mut page, "timeline", Some(&point));
    assert_eq!(sent(&rewound, "rewind")[0]["to"], 3);
    assert!(rewound["ask"].is_null());
}

#[test]
fn a_shell_runs_where_the_page_typed() {
    let glance = Glance {
        shells: vec![shell("shell", "/home")],
        ..Glance::default()
    };

    let mut page = Page::new();
    reach_head(&mut page, glance, None);

    // The ask is one text, said what it takes, and no rows to choose: return
    // runs the row its filter leaves chosen, which would take a typed
    // directory away before the command saw it.
    let asked = run(&mut page, "shell", None);
    assert_eq!(
        asked["ask"],
        json!({
            "name": "shell",
            "text": "",
            "choices": [],
            "hint": "where its commands run, such as a directory",
        })
    );

    // The one shell needs no naming, and its words go to the owner as one
    // word: a directory with a space in its name is one directory.
    let moved = run(&mut page, "shell", Some("/srv/my work"));
    assert_eq!(
        sent(&moved, "set")[0]["shell"],
        json!({"name": "shell", "words": ["/srv/my work"]})
    );

    // The whole of what was typed can name the shell and say where too.
    let named = run(&mut page, "shell", Some("shell /srv"));
    assert_eq!(
        sent(&named, "set")[0]["shell"],
        json!({"name": "shell", "words": ["/srv"]})
    );

    // Nothing after the name asks again for a where, keeping the name in the
    // field and saying nothing else: no change was asked for, so none is sent.
    let empty = run(&mut page, "shell", Some("shell  "));
    assert!(lines(&empty).is_empty());
    assert_eq!(
        empty["ask"],
        json!({
            "name": "shell",
            "text": "shell ",
            "choices": [],
            "hint": "where its commands run, such as a directory",
        })
    );
}

#[test]
fn a_shell_move_names_its_shell_and_waits_its_turn() {
    let glance = Glance {
        shells: vec![shell("shell", "/home"), shell("db", "/srv")],
        ..Glance::default()
    };

    let mut page = Page::new();
    reach_head(&mut page, glance.clone(), None);

    let moved = run(&mut page, "shell", Some("db /var/lib"));
    assert_eq!(
        sent(&moved, "set")[0]["shell"],
        json!({"name": "db", "words": ["/var/lib"]})
    );

    // A word that names no shell is the where of the first one, as the
    // terminal's own command reads it.
    let first = run(&mut page, "shell", Some("/var/lib"));
    assert_eq!(
        sent(&first, "set")[0]["shell"],
        json!({"name": "shell", "words": ["/var/lib"]})
    );

    // While a request or a call runs, the owner takes it at the next one.
    let runtime = lh_client::protocol::Runtime {
        defers_settings: true,
        ..Default::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
        runtime,
        catchup: Vec::new(),
    };
    page.down(&event(SESSION, head));
    let staged = run(&mut page, "shell", Some("db /var/lib"));
    assert_eq!(sent(&staged, "set").len(), 1);
    assert_eq!(notice_of(&staged), "taken on the next request".to_owned());
}

/// A profile a page is offered for a session not made yet, with the shells a
/// session of it runs its commands through.
fn offer(name: &str, shells: &[&str]) -> Offer {
    Offer {
        shells: (shells.iter()).map(|shell| (*shell).to_owned()).collect(),
        moving_shells: None,
        name: name.into(),
        efforts: None,
        effort: None,
        context_tokens: None,
    }
}

/// A page online, with `offers` answered: the state a person holds a new
/// session's settings in.
fn offered(offers: Vec<Offer>) -> Page {
    let mut page = Page::new();
    let read = [
        page.act(json!({"type": "connect", "client": CLIENT})),
        page.down(&hello()),
        page.down(&briefs(vec![brief(SESSION)])),
    ];
    let asked: Vec<_> = read
        .iter()
        .flat_map(|answer| sent(answer, "profiles"))
        .collect();
    let read = &asked[0];
    assert_eq!(asked.len(), 1, "the profiles are read once");
    let tag = read["tag"].as_u64().unwrap();

    page.down(&Down::Profiles {
        tag,
        profiles: offers,
    });
    page
}

#[test]
fn a_new_session_runs_where_the_page_said_its_shells_run() {
    let mut page = offered(vec![
        offer("main", &["shell", "db"]),
        offer("thin", &["shell"]),
    ]);

    // With no session shown the same command asks the same question.
    let asked = run(&mut page, "shell", None);
    assert_eq!(
        asked["ask"],
        json!({
            "name": "shell",
            "text": "",
            "choices": [],
            "hint": "where its commands run, such as a directory",
        })
    );

    // A where is held, not sent: there is no session to take it. The whole
    // of what was typed is the where, spaces and all.
    let held = run(&mut page, "shell", Some("/srv/my work"));
    assert!(lines(&held).is_empty(), "nothing is sent to no session");
    assert_eq!(notice_of(&held), "the next session starts there");
    assert_eq!(
        held["state"]["settings"]["shells"],
        json!([
            {"name": "shell", "moves": true, "now": "/srv/my work"},
            {"name": "db", "moves": true},
        ])
    );

    // A word that names a shell holds that one's where.
    let named = run(&mut page, "shell", Some("db /var/lib"));
    assert_eq!(named["state"]["settings"]["shells"][1]["now"], "/var/lib");

    // The session the next send makes takes both, each named, as
    // `--shell NAME=VALUE` gives them; from then on its shells are its own
    // to say.
    let made = page.act(json!({"type": "create"}));
    let create = &sent(&made, "create")[0];
    assert_eq!(
        create["shells"],
        json!([["db", "/var/lib"], ["shell", "/srv/my work"]])
    );
    let made_session = page.down(&Down::Created {
        tag: create["tag"].as_u64().unwrap(),
        session: "made".into(),
    });
    assert_eq!(made_session["state"]["selected"], "made");
    assert_eq!(made_session["state"]["settings"]["shells"], Value::Null);

    // Until its own glance comes the page waits, rather than saying of a
    // session with shells that it has none.
    let early = run(&mut page, "shell", Some("/srv"));
    assert!(lines(&early).is_empty());
    assert_eq!(notice_of(&early), "shell: the session has not answered yet");

    // The glance says what it runs through and where, and the same words
    // move it as move a session that has already run.
    let glance = Glance {
        profile: "main".into(),
        shells: vec![shell("shell", "/home")],
        ..Glance::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
        runtime: Default::default(),
        catchup: Vec::new(),
    };
    page.down(&event("made", head));
    let moved = run(&mut page, "shell", Some("/srv"));
    assert_eq!(sent(&moved, "set")[0]["session"], "made");
    assert_eq!(
        sent(&moved, "set")[0]["shell"],
        json!({"name": "shell", "words": ["/srv"]})
    );

    // A page back to no session held starts again from the profile's own.
    let clean = page.act(json!({"type": "select", "session": null}));
    assert_eq!(
        clean["state"]["settings"]["shells"],
        json!([{"name": "shell", "moves": true}, {"name": "db", "moves": true}])
    );
}

#[test]
fn a_held_shell_where_goes_with_a_profile_that_has_not_got_it() {
    let mut page = offered(vec![
        offer("main", &["shell", "db"]),
        offer("thin", &["shell"]),
    ]);

    run(&mut page, "shell", Some("/srv/my work"));
    run(&mut page, "shell", Some("db /var/lib"));

    // A shell the new profile has not got runs no command, so its where is
    // nothing to start a session with, as an effort it disallows is.
    let other = run(&mut page, "profile", Some("thin"));
    assert_eq!(
        other["state"]["settings"]["shells"],
        json!([{"name": "shell", "moves": true, "now": "/srv/my work"}])
    );

    // Coming back to the profile that has the shell does not bring the
    // where back: it was said of a session that is not being made.
    let back = run(&mut page, "profile", Some("main"));
    assert_eq!(
        back["state"]["settings"]["shells"],
        json!([
            {"name": "shell", "moves": true, "now": "/srv/my work"},
            {"name": "db", "moves": true},
        ])
    );
}

#[test]
fn a_shell_held_before_the_profiles_are_read_says_so() {
    let mut page = Page::new();
    reach_online(&mut page);

    // The page is online but the owner has not said what a session can be:
    // there is nothing to name, and the person hears that rather than
    // nothing at all.
    for arg in [None, Some("/srv")] {
        let held = run(&mut page, "shell", arg);
        assert!(lines(&held).is_empty(), "{arg:?}");
        assert_eq!(notice_of(&held), "not held: the profiles are not read yet");
    }
}

#[test]
fn a_session_without_a_shell_says_so() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);

    for arg in [None, Some("/srv")] {
        let answer = run(&mut page, "shell", arg);
        assert!(lines(&answer).is_empty(), "{arg:?}");
        assert_eq!(notice_of(&answer), "the session has no shell");
    }
}

#[test]
fn the_settings_say_where_each_shell_runs() {
    use lh_client::protocol::{PendingGlance, Runtime};

    let glance = Glance {
        home: Some("/home/user".into()),
        shells: vec![shell("shell", "/home/user/me"), shell("db", "/srv")],
        ..Glance::default()
    };

    let mut page = Page::new();
    let answer = reach_head(&mut page, glance.clone(), None);
    assert_eq!(
        answer["state"]["settings"]["shells"],
        json!([
            {"name": "shell", "moves": false, "now": "/bin/sh -c (cwd: ~/me)"},
            {"name": "db", "moves": false, "now": "/bin/sh -c (cwd: /srv)"},
        ])
    );

    // A change the owner staged for the next request shows beside the one in
    // force, and only for the shell it moved.
    let staged = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
        runtime: Runtime {
            pending: PendingGlance {
                shells: Some(vec![shell("shell", "/work"), shell("db", "/srv")]),
                ..Default::default()
            },
            // The shells a staged move names take no target of their own.
            moving_shells: Some(Vec::new()),
            ..Default::default()
        },
        catchup: Vec::new(),
    };
    let answer = page.down(&event(SESSION, staged));
    assert_eq!(
        answer["state"]["settings"]["shells"],
        json!([
            {
                "name": "shell",
                "moves": false,
                "now": "/bin/sh -c (cwd: ~/me)",
                "next": "/bin/sh -c (cwd: /work)",
            },
            {"name": "db", "moves": false, "now": "/bin/sh -c (cwd: /srv)"},
        ])
    );
}

#[test]
fn a_reply_finishes_what_a_command_began() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    let tag = |answer: &Value, kind: &str| sent(answer, kind)[0]["tag"].as_u64().unwrap();

    let warm = tag(&run(&mut page, "warm", None), "warm");
    assert!(
        lines(&run(&mut page, "warm", None)).is_empty(),
        "already warming"
    );
    let warmed = page.down(&Down::Done { tag: warm });
    assert_eq!(notice_of(&warmed), "cache warmed");

    // The profiles are read anew, and the reply asks.
    let asked = run(&mut page, "profile", None);
    assert!(asked.get("ask").is_none());
    let profiles = vec![Offer::named("fast")];
    let listed = page.down(&Down::Profiles {
        tag: tag(&asked, "profiles"),
        profiles,
    });
    let fast = json!({"name": "profile", "text": "", "choices": [["fast", "fast"]]});
    assert_eq!(listed["ask"], fast);

    // A choice is a row: the first line, bounded, of as many as are kept.
    let recall = tag(&run(&mut page, "recall", None), "recall");
    let long = format!("{}\nmore", "y".repeat(150));
    let mut prompts = vec![lh_client::protocol::Recalled::sent(long.clone())];
    prompts.extend((1..300).map(|at| lh_client::protocol::Recalled::sent(at.to_string())));
    let recalled = page.down(&Down::Recall {
        tag: recall,
        prompts,
    });
    let choices = recalled["ask"]["choices"].as_array().unwrap();
    assert_eq!(choices.len(), crate::coordinator::CHOICES_MOST);
    assert_eq!(choices[0], json!([format!("{}…", "y".repeat(100)), "0"]));
    assert_eq!(run(&mut page, "recall", Some("0"))["insert"], long);

    let fork = tag(&run(&mut page, "fork", None), "fork");
    let created = page.down(&Down::Created {
        tag: fork,
        session: "fork1".into(),
    });
    assert_eq!(created["state"]["selected"], "fork1");
    assert_eq!(run(&mut page, "before", None)["state"]["selected"], SESSION);

    // A reply that comes once the person went elsewhere asks nothing.
    let profiles = tag(&run(&mut page, "profile", None), "profiles");
    let elsewhere = page.act(json!({"type": "select", "session": null}));
    assert_eq!(elsewhere["state"]["selected"], Value::Null);
    let late = page.down(&Down::Profiles {
        tag: profiles,
        profiles: vec![Offer::named("fast")],
    });
    assert!(late.get("ask").is_none());
}

#[test]
fn model_asks_the_owner_for_its_models_and_offers_the_profiles_own_first() {
    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head(Glance::default(), None));

    // The models are read anew, and the reply asks.
    let asked = run(&mut page, "model", None);
    assert!(asked.get("ask").is_none());
    let tag = sent(&asked, "models")[0]["tag"].as_u64().unwrap();

    let listed = page.down(&Down::Models {
        tag,
        models: vec!["big".into(), "small".into()],
    });
    let ask = json!({
        "name": "model",
        "text": "",
        "choices": [["profile's own", ""], ["big", "big"], ["small", "small"]],
    });
    assert_eq!(listed["ask"], ask);
}

#[test]
fn a_late_models_reply_asks_nothing() {
    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head(Glance::default(), None));

    let tag = sent(&run(&mut page, "model", None), "models")[0]["tag"]
        .as_u64()
        .unwrap();
    // The person went elsewhere, and the reply finds no ask waiting for it.
    page.act(json!({"type": "select", "session": null}));
    let late = page.down(&Down::Models {
        tag,
        models: vec!["big".into()],
    });
    assert!(late.get("ask").is_none());
}

#[test]
fn choosing_the_profiles_own_model_sends_an_empty_model() {
    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head(Glance::default(), None));

    let tag = sent(&run(&mut page, "model", None), "models")[0]["tag"]
        .as_u64()
        .unwrap();
    page.down(&Down::Models {
        tag,
        models: vec!["big".into()],
    });
    // The page runs the row it picked with its value, which is the empty
    // name: the owner takes that to mean the profile's own model.
    let chosen = run(&mut page, "model", Some(""));
    assert_eq!(sent(&chosen, "set")[0]["model"], json!(""), "{chosen}");
}

#[test]
fn a_child_session_takes_no_model_and_is_told_so() {
    let mut page = online();
    let child = format!("{SESSION}/child");
    // The page follows only what the owner has listed, so the child is listed
    // before it is shown.
    page.down(&briefs(vec![brief(SESSION), brief(&child)]));
    page.act(json!({"type": "select", "session": child}));
    page.down(&event(
        &child,
        Event::Head {
            next: 0,
            glance: Box::new(Glance::default()),
            status: None,
            runtime: Default::default(),
            catchup: Vec::new(),
        },
    ));

    let answer = run(&mut page, "model", None);
    assert!(sent(&answer, "models").is_empty(), "{answer}");
    assert!(lines(&answer).is_empty(), "{answer}");
    assert_eq!(
        notice_of(&answer),
        format!("{child}: an agent goes with the session that began it")
    );
    assert_eq!(severity_of(&answer), "problem");
}

#[test]
fn a_model_chosen_with_no_session_open_is_the_next_sessions() {
    let mut page = online();

    let asked = run(&mut page, "model", None);
    assert_eq!(sent(&asked, "models").len(), 1);

    let chosen = run(&mut page, "model", Some("opus"));
    assert!(lines(&chosen).is_empty());
    assert_eq!(notice_of(&chosen), "the next session runs on opus");

    let made = page.act(json!({"type": "create"}));
    assert_eq!(sent(&made, "create")[0]["model"], "opus");
}

#[test]
fn an_answer_too_large_without_blocks_sheds_its_heavy_sections() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);

    let tag = sent(&run(&mut page, "profile", None), "profiles")[0]["tag"]
        .as_u64()
        .unwrap();
    let profiles = vec![Offer::named("x".repeat(100_000)); 25];
    let overflow = page.down(&Down::Profiles { tag, profiles });

    assert!(overflow.get("ask").is_none());
    assert_eq!(sections(&overflow), ["profiles"]);
    assert_eq!(overflow["state"]["profiles"], json!([]));
    assert_eq!(
        notice_of(&overflow),
        "profile: the choices exceed this page's size limit"
    );
}

#[test]
fn files_of_the_profile_load_by_name_and_go_with_the_prompt_that_mentions_them() {
    use lh_client::protocol::Loadable;

    let mut page = Page::new();
    let glance = Glance {
        profile: "dev".into(),
        ..Glance::default()
    };
    let head = reach_head(&mut page, glance, None);
    let loadable = sent(&head, "loadable");
    assert_eq!(loadable[0]["profile"], "dev");

    // A name the mention syntax cannot spell is no file to offer.
    let file = |name: &str| Loadable {
        name: name.into(),
        about: String::new(),
    };
    let listed = page.down(&Down::Loadable {
        tag: loadable[0]["tag"].as_u64().unwrap(),
        files: vec![file("skill/review.md"), file("bad name/file.md")],
    });
    assert_eq!(listed["state"]["loadable"][0]["name"], "skill/review.md");

    let text = "Please run @skill/review.md. Also ignore @unknown/file.md";
    let send = page.act(json!({"type": "send", "session": SESSION, "text": text}));
    assert_eq!(sent(&send, "prompt")[0]["load"], json!(["skill/review.md"]));
}

#[test]
fn a_withdrawn_prompt_comes_back_to_the_draft() {
    let other = "fedcba9876543210";
    let cases = [
        // The owner withdrew it: the turn did not end well.
        (
            CLIENT,
            None,
            false,
            "not sent, the turn did not end well: back in the draft",
        ),
        // This page withdrew it, though another wrote it.
        (
            other,
            Some(Phase::Thinking),
            false,
            "withdrawn: back in the draft",
        ),
        // This page withdrew it, and the turn ended before the record came.
        (
            CLIENT,
            Some(Phase::Thinking),
            true,
            "withdrawn: back in the draft",
        ),
    ];

    for (client, phase, ended, notice) in cases {
        let mut page = Page::new();
        let mut glance = Glance::default();
        glance.queue.push(accepted(client, 9, "queued"));
        reach_head(&mut page, glance, phase.map(status_of));

        if phase.is_some() {
            let withdraw = run(&mut page, "withdraw", None);
            assert_eq!(sent(&withdraw, "withdraw")[0]["inputs"], json!([9]));
        }
        if ended {
            let status = Event::Status {
                status: None,
                runtime: Default::default(),
            };
            page.down(&event(SESSION, status));
        }

        let answer = page.down(&record(0, Record::Withdrawn { inputs: vec![9] }));
        // What this page asked for it said itself; what the owner gave up
        // went unsent.
        let why = match phase.is_some() {
            true => "withdrawn",
            false => "not sent",
        };
        let text = json!({"session": SESSION, "text": "queued", "why": why});
        assert_eq!(answer["returned"], text, "{notice}");
        assert_eq!(notice_of(&answer), notice);

        let next = page.act(json!({"type": "sight", "now_ms": 1.0}));
        assert_eq!(next["returned"], Value::Null, "said once");
    }
}

/// The page looks again, away or not, with its setting.
fn look(page: &mut Page, now_ms: u64, away: bool, notify: &str) -> Value {
    page.act(json!({"type": "sight", "now_ms": now_ms, "away": away, "notify": notify}))
}

/// What rings by the time a need that begins now has stood long enough.
fn rung(page: &mut Page, now_ms: u64, away: bool, notify: &str) -> Value {
    assert_eq!(look(page, now_ms, away, notify)["notify"], Value::Null);
    look(page, now_ms + 1_500, away, notify)["notify"].clone()
}

#[test]
fn a_need_rings_once_it_stood_and_only_as_the_page_says() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    let with = |phase: Phase| Brief {
        phase: Some(phase),
        ..brief("s1")
    };

    // The first list of a page is no news, even of one asking.
    page.down(&briefs(vec![with(Phase::Approval)]));
    assert_eq!(rung(&mut page, 0, true, "all"), Value::Null);

    let mut now = 10_000;
    for (away, notify, rings) in [
        (true, "all", true),
        (true, "needed", true),
        (false, "all", false),
        (true, "off", false),
    ] {
        page.down(&briefs(vec![with(Phase::Tool)]));
        page.down(&briefs(vec![with(Phase::Approval)]));

        let said = rung(&mut page, now, away, notify);
        match rings {
            true => assert_eq!(
                said,
                json!({"session": "s1", "title": "s1", "body": "asks you"})
            ),
            false => assert_eq!(said, Value::Null, "{away} {notify}"),
        }
        assert_eq!(
            look(&mut page, now + 1_501, true, "all")["notify"],
            Value::Null
        );
        now += 10_000;
    }
}

#[test]
fn what_happened_while_the_page_was_offline_rings_when_it_is_back() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    let with = |phase: Phase| Brief {
        phase: Some(phase),
        ..brief("s1")
    };
    page.down(&briefs(vec![with(Phase::Tool)]));

    page.act(json!({"type": "lost"}));
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![with(Phase::Approval)]));
    assert_eq!(rung(&mut page, 0, true, "all")["session"], "s1");
}

#[test]
fn event_gap_on_selected_session_marks_blocks_dirty_and_clears_live_blocks() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    page.down(&record(0, started(1)));
    page.down(&status(Phase::Generating));

    let delta = Live::Delta(lh_client::protocol::Delta::Text("streaming".into()));
    let live = page.down(&event(SESSION, Event::Live(delta)));
    assert!(blocks(&live).iter().any(|b| b["id"] == "saying"));

    // Seq 5 when the next is 1: the live blocks go with the gap.
    let gapped = page.down(&record(5, said("future")));
    assert!(gapped["state"].get("blocks").is_some());
    assert!(!blocks(&gapped).iter().any(|b| b["id"] == "saying"));
}

#[test]
fn ancestor_sessions_queue_descendant_approvals_and_route_answers_to_each_child() {
    let mut page = page([started(1)]);
    let leaf1 = format!("{SESSION}/a/leaf1");
    let leaf2 = format!("{SESSION}/b/leaf2");
    let branch_b = format!("{SESSION}/b");
    let sibling_prefix = format!("{SESSION}2/leaf");

    page.down(&briefs(vec![
        brief(SESSION),
        brief(&branch_b),
        brief(&leaf1),
        brief(&leaf2),
        brief(&sibling_prefix),
    ]));
    page.down(&status(Phase::Agents));

    let ask_in = |session: &str, id: &str, cmd: &str, why: &str| Down::Asked {
        session: session.into(),
        asked: Some(lh_client::protocol::Asked {
            call: lh_core::conversation::Call::shell(
                id.into(),
                json!({"command": cmd}).to_string(),
            ),
            why: why.into(),
            loads: Vec::new(),
        }),
    };

    // Unrelated prefix-similar session is ignored.
    let unrelated = page.down(&ask_in(&sibling_prefix, "c0", "echo nope", "rule"));
    assert_eq!(unrelated["state"]["question"], Value::Null);

    // First descendant approval surfaces in root while keeping parent's phase.
    let first = page.down(&ask_in(&leaf1, "c1", "rm -rf target", "writes disk"));
    assert_eq!(first["state"]["phase"]["label"], "agents");
    assert_eq!(first["state"]["question"]["session"], leaf1);
    assert_eq!(first["state"]["question"]["from"], "a/leaf1");
    assert!(first["state"]["question"].get("queued").is_none());
    assert_eq!(first["state"]["question"]["tool"], "shell");
    let tok1 = first["state"]["question"]["token"]
        .as_str()
        .expect("token")
        .to_owned();

    // Second descendant joins behind the first with queued count 2.
    let second = page.down(&ask_in(&leaf2, "c2", "git push", "pushes"));
    assert_eq!(second["state"]["question"]["session"], leaf1);
    assert_eq!(second["state"]["question"]["from"], "a/leaf1");
    assert_eq!(second["state"]["question"]["queued"], 2);
    assert_eq!(second["state"]["question"]["token"], tok1);

    // Answering routes to leaf1 and advances immediately to leaf2.
    let answered = page.act(json!({
        "type": "answer",
        "session": SESSION,
        "token": tok1,
        "allow": true,
    }));
    let up = sent(&answered, "answer");
    assert_eq!(up.len(), 1);
    assert_eq!(up[0]["session"], leaf1);
    assert_eq!(up[0]["call"], "c1");
    assert_eq!(up[0]["approval"], "allow_once");
    assert_eq!(answered["state"]["question"]["session"], leaf2);
    assert_eq!(answered["state"]["question"]["from"], "b/leaf2");
    assert!(answered["state"]["question"].get("queued").is_none());
    let tok2 = answered["state"]["question"]["token"]
        .as_str()
        .expect("second token")
        .to_owned();
    assert_ne!(tok2, tok1);

    // Reusing tok1 is rejected.
    let stale = page.act(json!({
        "type": "answer",
        "session": SESSION,
        "token": tok1,
        "allow": true,
    }));
    assert!(sent(&stale, "answer").is_empty());

    // Switching to intermediate branch shows leaf2 attributed relative to that branch.
    let switched = page.act(json!({"type": "select", "session": branch_b}));
    assert_eq!(switched["state"]["question"]["session"], leaf2);
    assert_eq!(switched["state"]["question"]["from"], "leaf2");

    // Losing connection while leaf1's answer is still unacknowledged warns and clears queue.
    let lost = page.act(json!({"type": "lost"}));
    assert!(
        notice_of(&lost).contains("answer was sent"),
        "{}",
        notice_of(&lost)
    );
    assert_eq!(lost["state"]["question"], Value::Null);
}

#[test]
fn web_switch_commands_reflect_and_revert_staged_mid_turn_switches() {
    use lh_client::protocol::{PendingGlance, Runtime};
    use lh_core::record::Switch;

    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));

    let mut glance = Glance::default();
    glance
        .held
        .insert(Builtin::Mcp, vec!["jira".into(), "slack".into()]);
    glance.off.insert(Builtin::Mcp, ["slack".to_owned()].into());

    // Stage mid-turn switches: `jira` off, `slack` on.
    let runtime = Runtime {
        defers_settings: true,
        pending_settings: true,
        pending: PendingGlance {
            switches: vec![
                Switch {
                    tool: Builtin::Mcp,
                    name: "jira".into(),
                    on: false,
                },
                Switch {
                    tool: Builtin::Mcp,
                    name: "slack".into(),
                    on: true,
                },
            ],
            ..PendingGlance::default()
        },
        ..Runtime::default()
    };
    page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime,
            catchup: Vec::new(),
        },
    ));

    // Listing `/mcp` shows "(next)" labels reflecting staged effective states.
    let listed = run(&mut page, "mcp", None);
    assert_eq!(
        listed["ask"]["choices"],
        json!([
            ["jira · off (next)", "jira"],
            ["slack · on (next)", "slack"],
        ])
    );

    // Toggling `jira` again reverts it back to `on: true` (opposite of staged `false`).
    let reverted = run(&mut page, "mcp", Some("jira"));
    let set_ups = sent(&reverted, "set");
    assert_eq!(set_ups.len(), 1);
    assert_eq!(
        set_ups[0]["switch"],
        json!({"tool": "mcp", "name": "jira", "on": true})
    );

    // Toggling `slack` again reverts it back to `on: false` (opposite of staged `true`).
    let reverted = run(&mut page, "mcp", Some("slack"));
    let set_ups = sent(&reverted, "set");
    assert_eq!(set_ups.len(), 1);
    assert_eq!(
        set_ups[0]["switch"],
        json!({"tool": "mcp", "name": "slack", "on": false})
    );
}

#[test]
fn web_mid_turn_staged_profile_effort_and_deferred_notices() {
    use lh_client::protocol::{PendingGlance, Runtime};
    use lh_core::{model::Effort, record::Switch};

    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));

    let mut glance = Glance {
        profile: "dev".into(),
        model: "claude-opus".into(),
        effort: Some(Effort::High),
        ..Glance::default()
    };
    glance.held.insert(Builtin::Mcp, vec!["slack".into()]);

    // Stage profile + effort mid-turn without other pending settings.
    let headed = page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
            runtime: Runtime {
                can_compact: true,
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    profile: Some("fast".into()),
                    effort: Some(Some(Effort::Max)),
                    ..PendingGlance::default()
                },
                ..Runtime::default()
            },
            catchup: Vec::new(),
        },
    ));
    assert_eq!(
        headed["state"]["meta"],
        "dev → fast · claude-opus · high → max"
    );

    // Effort choices annotate `now` and `next`.
    let effort_ask = run(&mut page, "effort", None);
    let choices = effort_ask["ask"]["choices"].as_array().unwrap();
    assert!(choices.contains(&json!(["high · now", "high"])));
    assert!(choices.contains(&json!(["max · next", "max"])));
    assert!(choices.contains(&json!(["low", "low"])));

    // Profile choices annotate `now` and `next`.
    let asked = run(&mut page, "profile", None);
    let tag = sent(&asked, "profiles")[0]["tag"].as_u64().unwrap();
    let listed = page.down(&Down::Profiles {
        tag,
        profiles: vec![
            Offer::named("dev"),
            Offer::named("fast"),
            Offer::named("other"),
        ],
    });
    assert_eq!(
        listed["ask"]["choices"],
        json!([
            ["dev · now", "dev"],
            ["fast · next", "fast"],
            ["other", "other"],
        ])
    );

    // Deferred notices for mid-turn settings and compact, but not rename.
    assert_eq!(
        notice_of(&run(&mut page, "effort", Some("low"))),
        "taken on the next request"
    );
    assert_eq!(
        notice_of(&run(&mut page, "profile", Some("other"))),
        "taken on the next request"
    );
    assert_eq!(
        notice_of(&run(&mut page, "mcp", Some("slack"))),
        "taken on the next request"
    );
    assert_eq!(notice_of(&run(&mut page, "name", Some("renamed"))), "");
    assert_eq!(
        notice_of(&run(&mut page, "compact", None)),
        "compacts on the next request"
    );

    // Additional non-inline pending settings (switches) keep "settings pending" in meta.
    let with_switch = page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
            runtime: Runtime {
                can_compact: false,
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    profile: Some("fast".into()),
                    switches: vec![Switch {
                        tool: Builtin::Mcp,
                        name: "slack".into(),
                        on: false,
                    }],
                    ..PendingGlance::default()
                },
                ..Runtime::default()
            },
            catchup: Vec::new(),
        },
    ));
    assert_eq!(
        with_switch["state"]["meta"],
        "dev → fast · claude-opus · high · settings pending"
    );
    // Compact does not promise deferral when `can_compact` is false.
    assert_eq!(notice_of(&run(&mut page, "compact", None)), "");

    // Reverted mid-turn switch alongside staged profile/effort does not show "settings pending".
    let reverted_switch = page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(glance.clone()),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    profile: Some("fast".into()),
                    switches: vec![Switch {
                        tool: Builtin::Mcp,
                        name: "slack".into(),
                        on: true,
                    }],
                    ..PendingGlance::default()
                },
                ..Runtime::default()
            },
            catchup: Vec::new(),
        },
    ));
    assert_eq!(
        reverted_switch["state"]["meta"],
        "dev → fast · claude-opus · high"
    );

    // Reverted profile/effort back to committed values while pending_settings stays true
    // does not spuriously show "settings pending".
    let reverted_all = page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: Runtime {
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    profile: Some("dev".into()),
                    effort: Some(Some(Effort::High)),
                    ..PendingGlance::default()
                },
                ..Runtime::default()
            },
            catchup: Vec::new(),
        },
    ));
    assert_eq!(reverted_all["state"]["meta"], "dev · claude-opus · high");

    // Offline preserves the connection-lost notice instead of deferred notices.
    page.act(json!({"type": "lost"}));
    assert_eq!(
        notice_of(&run(&mut page, "effort", Some("low"))),
        "not updated: there is no connection to lh"
    );
    assert_eq!(
        notice_of(&run(&mut page, "compact", None)),
        "not compacted: there is no connection to lh"
    );
}

#[test]
fn an_answer_naming_a_child_session_is_no_consent_for_its_approval() {
    let (mut page, leaves) = asking_beneath(&["a/leaf"]);
    let leaf = leaves[0].clone();
    let answer = page.act(json!({"type": "select", "session": SESSION}));
    let token = answer["state"]["question"]["token"]
        .as_str()
        .expect("a token")
        .to_owned();
    assert_eq!(answer["state"]["question"]["session"], leaf);

    // The child that asks is not the session on screen: the id a page sends
    // is the selected one, and no other gives consent.
    let refused = raw(
        &mut page,
        &format!(r#"{{"type":"answer","session":"{leaf}","token":"{token}","allow":true}}"#),
    );
    assert!(sent(&refused, "answer").is_empty());
    assert_eq!(
        notice_of(&refused),
        "that approval is out of date: read it again"
    );
    assert_eq!(
        refused["state"]["question"]["token"], token,
        "it still asks"
    );

    // The selected session's own id answers it, and the answer goes to the
    // child that asks.
    let answered = page.act(json!({
        "type": "answer",
        "session": SESSION,
        "token": token,
        "allow": true,
    }));
    let up = sent(&answered, "answer");

    assert_eq!(up.len(), 1);
    assert_eq!(up[0]["session"], leaf);
    assert_eq!(up[0]["call"], "c0");
}

#[test]
fn review_steps_the_approvals_waiting_beneath_the_session_shown() {
    let (mut page, leaves) = asking_beneath(&["a", "b", "c"]);
    let answer = page.act(json!({"type": "select", "session": SESSION}));
    let first = &answer["state"]["question"];

    assert_eq!(first["session"], leaves[0]);
    assert_eq!(first["queued"], 3);
    assert_eq!(first["index"], 1);

    let mut token = question_token(&answer);
    let second = stepped(&mut page, "next", &token);

    assert_eq!(second["state"]["question"]["session"], leaves[1]);
    assert_eq!(second["state"]["question"]["index"], 2);
    assert!(sent(&second, "answer").is_empty(), "a look sends nothing");

    token = question_token(&second);
    let third = stepped(&mut page, "next", &token);

    assert_eq!(third["state"]["question"]["session"], leaves[2]);
    assert_eq!(third["state"]["question"]["index"], 3);

    // The queue is a ring: the one after the last is the first, and the one
    // before the first is the last.
    token = question_token(&third);
    let wrapped = stepped(&mut page, "next", &token);

    assert_eq!(wrapped["state"]["question"]["session"], leaves[0]);
    assert_eq!(wrapped["state"]["question"]["index"], 1);

    token = question_token(&wrapped);
    let back = stepped(&mut page, "prev", &token);

    assert_eq!(back["state"]["question"]["session"], leaves[2]);
    assert_eq!(back["state"]["question"]["index"], 3);

    token = question_token(&back);
    let back = stepped(&mut page, "prev", &token);

    assert_eq!(back["state"]["question"]["session"], leaves[1]);
    assert_eq!(back["state"]["question"]["index"], 2);

    // A control drawn for another queue is no step.
    let stale = stepped(&mut page, "next", "0000000000000000");

    assert_eq!(
        notice_of(&stale),
        "that approval is out of date: read it again"
    );
    assert_eq!(
        stale["state"]["question"]["session"], leaves[1],
        "still there"
    );

    // The one shown is the one answered, and the queue goes back to its head.
    token = question_token(&stale);
    let answered = page.act(json!({
        "type": "answer",
        "session": SESSION,
        "token": token,
        "allow": true,
    }));
    assert_eq!(sent(&answered, "answer")[0]["session"], leaves[1]);
    assert_eq!(answered["state"]["question"]["session"], leaves[0]);
    assert_eq!(answered["state"]["question"]["queued"], 2);
    assert_eq!(answered["state"]["question"]["index"], 1);

    // Another session shown, and back: the queue begins again at its head.
    page.act(json!({"type": "select", "session": "other"}));
    let again = page.act(json!({"type": "select", "session": SESSION}));
    assert_eq!(again["state"]["question"]["session"], leaves[0]);
    assert_eq!(again["state"]["question"]["index"], 1);
}

#[test]
fn a_single_approval_is_no_queue_to_step_and_a_loss_forgets_where_it_was() {
    let (mut page, leaves) = asking_beneath(&["a"]);
    let answer = page.act(json!({"type": "select", "session": SESSION}));
    let question = &answer["state"]["question"];

    assert_eq!(question["session"], leaves[0]);
    assert!(question.get("queued").is_none(), "one waits, not a queue");
    assert!(question.get("index").is_none(), "one waits, not a queue");

    let token = question_token(&answer);
    let step = stepped(&mut page, "next", &token);
    assert_eq!(notice_of(&step), "no other approval is waiting");
    assert_eq!(step["state"]["question"]["session"], leaves[0]);

    // Stepped to the second of two, then the connection goes: the queue
    // that comes back begins at its head.
    let (mut page, leaves) = asking_beneath(&["a", "b"]);
    let answer = page.act(json!({"type": "select", "session": SESSION}));
    let token = question_token(&answer);
    let moved = stepped(&mut page, "next", &token);
    assert_eq!(moved["state"]["question"]["session"], leaves[1]);

    page.act(json!({"type": "lost"}));
    reach_online_among(&mut page, &["other", &leaves[0], &leaves[1]]);
    page.down(&head_of(SESSION, 7));
    page.down(&asked_in(&leaves[0], "c0", "echo"));
    page.down(&asked_in(&leaves[1], "c1", "echo"));

    let back = page.act(json!({"type": "select", "session": SESSION}));
    assert_eq!(back["state"]["question"]["session"], leaves[0]);
    assert_eq!(back["state"]["question"]["index"], 1);
}

#[test]
fn a_steer_sends_the_queue_into_the_running_turn_and_a_deciding_approval_hides_it() {
    let other = "fedcba9876543210";
    let mut glance = Glance::default();
    glance.queue.push(accepted(other, 9, "queued"));

    let mut page = Page::new();
    let answer = reach_head(&mut page, glance, Some(status_of(Phase::Thinking)));
    assert_eq!(answer["state"]["can_steer"], json!(true));

    let steer = raw(
        &mut page,
        &format!(r#"{{"type":"steer","session":"{SESSION}"}}"#),
    );
    assert_eq!(
        sent(&steer, "steer"),
        vec![json!({"type": "steer", "session": SESSION})]
    );

    // Nothing queued: there is nothing to steer, and the control says so.
    let mut page = Page::new();
    let answer = reach_head(
        &mut page,
        Glance::default(),
        Some(status_of(Phase::Thinking)),
    );
    assert_eq!(answer["state"].get("can_steer"), None);

    let steer = raw(
        &mut page,
        &format!(r#"{{"type":"steer","session":"{SESSION}"}}"#),
    );
    assert!(sent(&steer, "steer").is_empty());
    assert_eq!(notice_of(&steer), "nothing is queued to send now");

    // An approval waiting is decided first: a steer would cancel it.
    let mut glance = Glance::default();
    glance.queue.push(accepted(other, 9, "queued"));
    let mut page = Page::new();
    reach_online(&mut page);
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head(glance, Some(status_of(Phase::Approval))));
    page.down(&record(0, started(1)));
    page.down(&record(1, called("c1")));
    let answer = page.down(&asked("c1"));
    assert_eq!(answer["state"]["question"]["tool"], "shell");
    assert_eq!(answer["state"].get("can_steer"), None);

    let steer = raw(
        &mut page,
        &format!(r#"{{"type":"steer","session":"{SESSION}"}}"#),
    );
    assert!(sent(&steer, "steer").is_empty());
    assert_eq!(notice_of(&steer), "decide the pending approval first");
}

#[test]
fn the_prompt_this_page_went_back_before_is_the_persons_again() {
    let records = [
        started(1),
        told("first prompt"),
        said("an answer"),
        done(1),
        started(2),
        told("second prompt"),
    ];
    let mut page = page(records);
    let rewound = run(&mut page, "timeline", Some(&format!("{SESSION}:5!")));
    assert_eq!(sent(&rewound, "rewind")[0]["to"], 5);

    // The prompt leaves the transcript with the rewind: it is the person's to
    // send again, said once, and only when the session went back to it.
    page.down(&record(7, record_of(json!({"type": "rewind", "to": 1}))));
    let elsewhere = page.act(json!({"type": "sight", "now_ms": 1.0}));
    assert_eq!(
        elsewhere["returned"],
        Value::Null,
        "not the point asked for"
    );

    let back = page.down(&record(8, record_of(json!({"type": "rewind", "to": 5}))));
    assert_eq!(
        back["returned"],
        json!({
            "session": SESSION,
            "text": "second prompt",
            "why": "rewound",
            // The owner's recall window was never asked here, so it holds
            // nothing: the page adds the prompt to the draft rather than
            // saying it is somewhere it is not.
            "recalled": false,
        })
    );
    let again = page.act(json!({"type": "sight", "now_ms": 2.0}));
    assert_eq!(again["returned"], Value::Null, "said once");

    // A rewind this page never asked for takes nothing out of its hands, and
    // puts nothing in them.
    let mut theirs = among(&[]);
    for (seq, said) in (1..).zip([started(1), told("first prompt"), said("an answer"), done(1)]) {
        theirs.down(&record(seq, said));
    }
    theirs.down(&record(5, record_of(json!({"type": "rewind", "to": 1}))));
    let untouched = theirs.act(json!({"type": "sight", "now_ms": 3.0}));
    assert_eq!(untouched["returned"], Value::Null);
}

#[test]
fn a_prompt_of_the_transcript_rewinds_through_its_own_confirmation_only() {
    let records = [
        started(1),
        told("first prompt"),
        said("an answer"),
        done(1),
        started(2),
        told("second prompt"),
    ];
    let mut page = page(records);

    let asked = raw(
        &mut page,
        &format!(r#"{{"type":"rewind","session":"{SESSION}","block":"6:user"}}"#),
    );
    assert_eq!(
        asked["ask"],
        json!({
            "name": "timeline",
            "text": null,
            "choices": [["back to before: second prompt", format!("{SESSION}:5!")]],
        })
    );

    // The confirmation is the palette's own: the same line goes out.
    let rewound = run(&mut page, "timeline", Some(&format!("{SESSION}:5!")));
    assert_eq!(sent(&rewound, "rewind")[0]["to"], 5);
    assert_eq!(sent(&rewound, "rewind")[0]["session"], SESSION);

    // What is not a prompt of the session shown is no point to go back to.
    for block in ["1:turn", "3:text", "thinking", "9:user", "6:work0"] {
        let refused = raw(
            &mut page,
            &format!(r#"{{"type":"rewind","session":"{SESSION}","block":"{block}"}}"#),
        );
        assert!(
            refused.get("ask").is_none(),
            "{block} is no point to rewind to"
        );
    }
    let not_prompt = raw(
        &mut page,
        &format!(r#"{{"type":"rewind","session":"{SESSION}","block":"1:turn"}}"#),
    );
    assert_eq!(notice_of(&not_prompt), "not rewound: that is not a prompt");

    let elsewhere = raw(
        &mut page,
        r#"{"type":"rewind","session":"other","block":"6:user"}"#,
    );
    assert!(elsewhere.get("ask").is_none(), "not the session shown");

    // A turn running is no time to rewind.
    page.down(&status(Phase::Thinking));
    let running = raw(
        &mut page,
        &format!(r#"{{"type":"rewind","session":"{SESSION}","block":"6:user"}}"#),
    );
    assert!(running.get("ask").is_none());
    assert_eq!(notice_of(&running), "a turn runs: go back when it ends");

    let stopped = Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: None,
            runtime: Default::default(),
        },
    };
    page.down(&stopped);

    // What a rewind left behind is still a point of the timeline: the branch
    // it left can be gone back to.
    page.down(&record(7, record_of(json!({"type": "rewind", "to": 1}))));
    let branch = raw(
        &mut page,
        &format!(r#"{{"type":"rewind","session":"{SESSION}","block":"6:user"}}"#),
    );
    assert!(
        branch.get("ask").is_some(),
        "the prompt the rewind left behind is still a point"
    );
}

/// A page that followed a turn with a prompt and the calls of its reply: the
/// records the timeline below is made of.
fn a_turn_with_calls(page: &mut Page) {
    page.down(&record(0, started(1)));
    page.down(&record(
        1,
        record_of(
            json!({"type": "message", "input": 1, "message": {"role": "user", "content": "go"}}),
        ),
    ));
    page.down(&record(
        2,
        record_of(json!({"type": "message", "message": {"role": "assistant", "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"ls\"}"}},
            {"id": "b", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"cargo test\"}"}},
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
    page.down(&record(5, done(1)));
}

#[test]
fn the_timeline_reads_as_the_tree_the_points_make() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    a_turn_with_calls(&mut page);
    page.down(&record(6, started(2)));
    page.down(&record(7, told("again")));

    // A call hangs under the prompt that made it, set in by how deep it
    // stands and named by that prompt: a list has no branch of its own to
    // read it from. The state the conversation stands at is no row at all.
    let choices = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    assert_eq!(
        choices,
        json!([
            ["go", format!("{SESSION}:0")],
            [
                "\u{a0}\u{a0}go › call · shell: ls · ok",
                format!("{SESSION}:2")
            ],
            [
                "\u{a0}\u{a0}go › call · shell: cargo test · exit 1",
                format!("{SESSION}:3")
            ],
            ["\u{a0}\u{a0}\u{a0}\u{a0}again", format!("{SESSION}:6")],
        ])
    );
}

#[test]
fn prompts_that_read_alike_are_told_apart_by_the_order_they_were_written_in() {
    // One prompt sent from the state the first was sent from: the two read
    // alike, and stand where the tree makes them siblings.
    let records = [
        started(1),
        told("same"),
        said("one"),
        done(1),
        record_of(json!({"type": "rewind", "to": 1})),
        started(2),
        told("same"),
        said("two"),
        done(2),
    ];
    let mut page = page(records);

    let choices = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    assert_eq!(
        choices,
        json!([
            ["same (1 of 2)", format!("{SESSION}:1")],
            [
                "\u{a0}\u{a0}end · where that branch ended",
                format!("{SESSION}:3")
            ],
            ["same (2 of 2)", format!("{SESSION}:6")],
        ])
    );
}

#[test]
fn every_row_the_timeline_offers_goes_back_at_once() {
    let records = [
        started(1),
        told("same"),
        said("one"),
        done(1),
        record_of(json!({"type": "rewind", "to": 1})),
        started(2),
        told("same"),
        said("two"),
        done(2),
    ];
    let mut page = page(records);

    // Nothing is lost by going back, so nothing is confirmed: a row of the
    // palette's own goes at once, as it does in the terminal.
    let rows = run(&mut page, "timeline", None)["ask"]["choices"]
        .as_array()
        .cloned()
        .expect("rows to choose");
    assert!(!rows.is_empty());

    for row in rows {
        let value = row[1].as_str().expect("a value").to_owned();
        let answer = run(&mut page, "timeline", Some(&value));
        let rewound = sent(&answer, "rewind");

        assert_eq!(rewound.len(), 1, "{value} goes back");
        assert_eq!(format!("{SESSION}:{}", rewound[0]["to"]), value);
        assert!(answer["ask"].is_null(), "{value} asks nothing");
        assert_eq!(notice_of(&answer), "going back…");
    }
}

#[test]
fn a_jump_before_a_call_leaves_the_draft_alone() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    a_turn_with_calls(&mut page);

    // Before a prompt, the prompt is the person's again once the session went
    // back, and no earlier.
    let answer = run(&mut page, "timeline", Some(&format!("{SESSION}:0")));
    assert_eq!(sent(&answer, "rewind")[0]["to"], 0);
    let back = page.down(&record(6, record_of(json!({"type": "rewind", "to": 0}))));
    assert_eq!(back["returned"]["text"], "go");
    assert_eq!(notice_of(&back), "", "the log has it now");

    // Before a call, what going there runs is the call's own: the row it
    // stands before is no prompt to put in the draft.
    let answer = run(&mut page, "timeline", Some(&format!("{SESSION}:3")));
    assert_eq!(sent(&answer, "rewind")[0]["to"], 3);
    let back = page.down(&record(7, record_of(json!({"type": "rewind", "to": 3}))));
    assert_eq!(back["returned"], Value::Null, "no prompt of the person's");
    assert!(back.get("insert").is_none(), "nothing typed for them");
}

#[test]
fn a_jump_the_owner_refused_puts_no_prompt_in_the_draft() {
    let mut page = page([started(1), told("first prompt"), said("an answer"), done(1)]);

    let rows = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    assert_eq!(rows, json!([["first prompt", format!("{SESSION}:1")]]));

    let answer = run(&mut page, "timeline", Some(&format!("{SESSION}:1")));
    let tag = sent(&answer, "rewind")[0]["tag"].as_u64().expect("a tag");
    let refused = page.down(&Down::Failed {
        tag,
        error: lh_client::protocol::WireError::from(&lh_core::Error::new("CallsPending")),
    });
    assert!(
        notice_of(&refused).starts_with("not done"),
        "the page is told why"
    );

    // Another client goes back to the same point: this page's ask was
    // refused, so nothing of that point is this page's to put in the draft.
    let theirs = page.down(&record(5, record_of(json!({"type": "rewind", "to": 1}))));
    assert_eq!(theirs["returned"], Value::Null);
    assert!(theirs.get("insert").is_none());

    // A jump of its own, taken, still puts the prompt back.
    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "second"}));
    assert_eq!(sent(&answer, "prompt").len(), 1);
    page.down(&record(6, told("second")));
    let answer = run(&mut page, "timeline", Some(&format!("{SESSION}:5")));
    let tag = sent(&answer, "rewind")[0]["tag"].as_u64().expect("a tag");
    let back = page.down(&Down::Done { tag });
    assert!(back.get("returned").is_none(), "not before the record");
    let back = page.down(&record(7, record_of(json!({"type": "rewind", "to": 5}))));
    assert_eq!(back["returned"]["text"], "second");
}

#[test]
fn the_timeline_offers_the_page_before_when_the_window_begins_mid_log() {
    let mut page = page([]);
    let head = page.down(&head_of(SESSION, 13));
    let read = sent(&head, "read").pop().expect("a page of the log");
    let tag = read["tag"].as_u64().expect("a tag");
    page.down(&page_of(SESSION, tag, 11, vec![started(2), done(2)]));

    // The conversation stands before what the window holds: a row says so,
    // and the page before is read now, so that the next look has it.
    let asked = run(&mut page, "timeline", None);
    let choices = asked["ask"]["choices"].clone();
    assert_eq!(
        choices[0],
        json!(["earlier… · before the history this window holds", "earlier"])
    );
    let before = sent(&asked, "read").pop().expect("the page before");
    assert_eq!(before["before"], 11);

    // The row reads it too, where nothing else has.
    let mut page = crate::tests::page([]);
    let head = page.down(&head_of(SESSION, 13));
    let read = sent(&head, "read").pop().expect("a page of the log");
    let tag = read["tag"].as_u64().expect("a tag");
    page.down(&page_of(SESSION, tag, 11, vec![started(2), done(2)]));
    let answer = run(&mut page, "timeline", Some("earlier"));
    let before = sent(&answer, "read").pop().expect("the page before");
    assert_eq!(before["before"], 11);
}

#[test]
fn the_timeline_that_changes_nothing_is_said_in_the_terminals_words() {
    // The only point of this log is the one the conversation stands on.
    let mut page = page([started(1)]);

    let answer = run(&mut page, "timeline", None);

    assert!(answer["ask"].is_null(), "no row to choose");
    assert_eq!(notice_of(&answer), "there is no prompt to go back to yet");
}

#[test]
fn the_way_back_is_drawn_only_where_a_jump_changes_something() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    a_turn_with_calls(&mut page);
    page.down(&record(6, started(2)));
    page.down(&record(7, told("again")));

    // Each prompt before the point the conversation stands on can go back.
    let answer = page.act(json!({"type": "sight", "now_ms": 1.0}));
    assert_eq!(answer["state"]["rewindable"], json!(["1:user", "7:user"]));

    // A turn at work refuses a jump, and a control that is no way back is no
    // control.
    let running = page.down(&status(Phase::Thinking));
    assert!(running["state"].get("rewindable").is_none());

    let refused = raw(
        &mut page,
        &format!(r#"{{"type":"rewind","session":"{SESSION}","block":"1:user"}}"#),
    );
    assert!(refused.get("ask").is_none());
    assert_eq!(notice_of(&refused), "a turn runs: go back when it ends");

    let stopped = Down::Event {
        session: SESSION.into(),
        event: Event::Status {
            status: None,
            runtime: Default::default(),
        },
    };
    page.down(&stopped);
    page.down(&record(8, said("answer")));
    page.down(&record(9, done(2)));

    // The point the conversation stands on is no way back, and no row of the
    // palette's either.
    let back = run(&mut page, "timeline", Some(&format!("{SESSION}:8")));
    assert!(back.get("ask").is_none());
    assert_eq!(notice_of(&back), "already here");

    // A prompt of another session's is no jump this page asks about.
    let elsewhere = raw(
        &mut page,
        r#"{"type":"rewind","session":"other","block":"7:user"}"#,
    );
    assert!(elsewhere.get("ask").is_none());
    assert_eq!(
        notice_of(&elsewhere),
        "not rewound: that is not the session on screen"
    );

    // What is no prompt of the session shown is no jump either.
    let not_prompt = raw(
        &mut page,
        &format!(r#"{{"type":"rewind","session":"{SESSION}","block":"8:text"}}"#),
    );
    assert_eq!(notice_of(&not_prompt), "not rewound: that is not a prompt");
}

#[test]
fn the_files_of_the_profile_on_screen_are_said_again_only_when_they_change() {
    use lh_client::protocol::Loadable;

    let mut page = Page::new();
    let glance = Glance {
        profile: "dev".into(),
        ..Glance::default()
    };
    reach_online_among(&mut page, &["other"]);
    page.act(json!({"type": "select", "session": SESSION}));
    let shown = page.down(&head(glance, None));
    let read = sent(&shown, "loadable");
    assert_eq!(read[0]["profile"], "dev");
    assert_eq!(shown["state"]["loadable"], json!([]), "none offered yet");

    let files = vec![
        Loadable {
            name: "skill/review.md".into(),
            about: "how to review".into(),
        },
        Loadable {
            name: "bad name/file.md".into(),
            about: String::new(),
        },
    ];
    let listed = page.down(&Down::Loadable {
        tag: read[0]["tag"].as_u64().unwrap(),
        files,
    });
    let review = json!([{"name": "skill/review.md", "about": "how to review"}]);
    assert_eq!(listed["state"]["loadable"], review);

    // Unchanged since: what the page holds is what it has.
    let next = page.act(json!({"type": "sight", "now_ms": 1.0}));
    assert!(next["state"].get("loadable").is_none());

    // Another session is another profile's: none of these files is offered.
    let elsewhere = page.act(json!({"type": "select", "session": "other"}));
    assert_eq!(elsewhere["state"]["loadable"], json!([]));

    // And back: the profile on screen is the one these are for.
    let back = page.act(json!({"type": "select", "session": SESSION}));
    assert_eq!(back["state"]["loadable"], review);
    assert!(
        page.act(json!({"type": "sight", "now_ms": 2.0}))["state"]
            .get("loadable")
            .is_none()
    );

    // Files that never come are no files: the stale ones are not offered.
    let mut page = Page::new();
    let glance = Glance {
        profile: "dev".into(),
        ..Glance::default()
    };
    reach_online(&mut page);
    page.act(json!({"type": "select", "session": SESSION}));
    let shown = page.down(&head(glance, None));
    let tag = sent(&shown, "loadable")[0]["tag"].as_u64().unwrap();
    let failed = page.down(&Down::Failed {
        tag,
        error: lh_client::protocol::WireError::from(&lh_core::Error::new("NotOurs")),
    });
    assert_eq!(failed["state"]["loadable"], json!([]));
    assert!(
        page.act(json!({"type": "sight", "now_ms": 3.0}))["state"]
            .get("loadable")
            .is_none()
    );
}

#[test]
fn the_zoom_and_how_full_the_context_is_are_said_apart_from_the_line() {
    let mut page = page([]);
    let shown = page.act(json!({"type": "select", "session": SESSION}));

    assert_eq!(
        shown["state"]["zoom"], "story",
        "the level a page begins at"
    );

    // The widest level carries the one name the line and the page share.
    for level in ["steps", "everything", "story"] {
        assert_eq!(run(&mut page, "zoom", None)["state"]["zoom"], level);
    }

    // Both numbers said: a hundredth of the window, and no more than all
    // of it however much the owner counted.
    let gauge = |page: &mut Page, used: Option<u64>, window: Option<u64>| {
        let runtime = lh_client::protocol::Runtime {
            context_used: used,
            context_tokens: window,
            ..Default::default()
        };

        page.down(&event(
            SESSION,
            Event::Status {
                status: None,
                runtime,
            },
        ))
    };

    let answer = gauge(&mut page, Some(12_000), Some(200_000));
    assert_eq!(answer["state"]["context_percent"], json!(6));
    assert_eq!(
        answer["state"]["context"], "6%",
        "the bar's numbers, in the terminal's words"
    );

    let answer = gauge(&mut page, Some(0), Some(200_000));
    assert_eq!(answer["state"]["context_percent"], json!(0));

    let answer = gauge(&mut page, Some(250_000), Some(200_000));
    assert_eq!(answer["state"]["context_percent"], json!(100), "all of it");

    // A window that holds nothing, and a gauge with a number missing: no
    // fullness is known, and none is said.
    for (used, window) in [
        (Some(12_000), Some(0)),
        (Some(12_000), None),
        (None, Some(200_000)),
    ] {
        let answer = gauge(&mut page, used, window);
        assert!(
            answer["state"].get("context_percent").is_none(),
            "{used:?} of {window:?}"
        );
    }
}

/// A file the owner stored, as the answer to an upload says it.
fn uploaded(id: &str, name: &str, kind: UploadedKind, bytes: usize) -> Uploaded {
    Uploaded {
        id: id.repeat(64),
        name: name.into(),
        kind,
        bytes,
    }
}

#[test]
fn a_block_says_whether_it_folds_and_what_it_holds() {
    // A prompt (plain), a list of two calls (a group), and each call (a leaf).
    let mut page = page([started(1)]);
    page.down(&record(
        2,
        record_of(json!({"type": "message", "message": {"role": "user", "content": "run it"}})),
    ));
    page.down(&record(
        3,
        record_of(json!({"type": "message", "message": {"role": "assistant", "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"ls\"}"}},
            {"id": "b", "type": "function", "function": {"name": "shell", "arguments": "{\"command\":\"pwd\"}"}},
        ]}})),
    ));
    for (seq, id) in [(4, "a"), (5, "b")] {
        page.down(&record(
            seq,
            record_of(json!({"type": "message", "message": {
                "role": "tool",
                "tool_call_id": id,
                "content": "said",
                "result": {"status": "exited", "exit_code": 0},
            }})),
        ));
    }

    // Story, the level a page begins at: the list a turn made folds what it
    // holds, and a call stands as a closed leaf.
    let story = page.down(&record(6, done(1)));
    assert_eq!(story["state"]["zoom"], "story");
    assert!(block(&story, "3:work1").get("open").is_none());
    assert_eq!(block(&story, "3:work1")["group"], json!(true));
    assert!(block(&story, "3:call0").get("open").is_none());
    assert!(block(&story, "3:call0").get("group").is_none());
    assert!(block(&story, "2:user").get("open").is_none());
    assert!(block(&story, "2:user").get("group").is_none());

    // Steps: the list opens and says what it did, a call's body still shut.
    let steps = run(&mut page, "zoom", None);
    assert_eq!(steps["state"]["zoom"], "steps");
    assert_eq!(block(&steps, "3:work1")["open"], json!(true));
    assert_eq!(block(&steps, "3:work1")["group"], json!(true));
    assert!(block(&steps, "3:call0").get("open").is_none());
    assert!(block(&steps, "3:call0").get("group").is_none());

    // Everything: what each call holds shows too, and the end of the turn.
    let everything = run(&mut page, "zoom", None);
    assert_eq!(everything["state"]["zoom"], "everything");
    assert_eq!(block(&everything, "3:call0")["open"], json!(true));
    assert!(block(&everything, "3:call0").get("group").is_none());
    assert_eq!(block(&everything, "3:work1")["open"], json!(true));
    assert_eq!(block(&everything, "footer:1:turn")["open"], json!(true));
    assert!(block(&everything, "footer:1:turn").get("group").is_none());

    // Back around to the level it began at: the same flags as the first pass.
    let again = run(&mut page, "zoom", None);
    assert_eq!(again["state"]["zoom"], "story");
    assert!(block(&again, "3:work1").get("open").is_none());
    assert_eq!(block(&again, "3:work1")["group"], json!(true));
    assert!(block(&again, "3:call0").get("open").is_none());
}

#[test]
fn the_settings_a_composer_offers_are_structured_and_every_effort_runs() {
    use lh_client::protocol::{PendingGlance, Runtime};
    use lh_core::model::Effort;

    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));
    let answer = page.down(&head(Glance::default(), None));

    // The session has said nothing yet: every effort it could run at, and no
    // value passed off as one it runs at.
    assert_eq!(answer["state"]["settings"]["profile"], json!({}));
    assert_eq!(answer["state"]["settings"]["effort"], json!({}));
    let efforts = answer["state"]["settings"]["efforts"].as_array().unwrap();
    let labels: Vec<&str> = efforts
        .iter()
        .map(|label| label.as_str().unwrap())
        .collect();
    assert_eq!(
        labels,
        [
            "default", "none", "minimal", "low", "medium", "high", "xhigh", "max"
        ]
    );
    for label in labels {
        assert!(Effort::parse(label).is_some(), "{label} runs");
    }

    // Now it says what it runs on, and what a mid-turn change staged.
    let glance = Glance {
        profile: "dev".into(),
        effort: Some(Effort::High),
        ..Glance::default()
    };
    let runtime = Runtime {
        pending: PendingGlance {
            profile: Some("fast".into()),
            effort: Some(None),
            ..Default::default()
        },
        efforts: Some(vec![Effort::Default, Effort::Low, Effort::High]),
        ..Default::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(glance),
        status: None,
        runtime,
        catchup: Vec::new(),
    };
    let answer = page.down(&event(SESSION, head));
    assert_eq!(
        answer["state"]["settings"],
        json!({
            "profile": {"now": "dev", "next": "fast"},
            "effort": {"now": "high", "next": "default"},
            "efforts": ["default", "low", "high"],
        })
    );

    // A staged value equal to the one in force is no change to show.
    let runtime = Runtime {
        pending: PendingGlance {
            profile: Some("dev".into()),
            effort: Some(Some(Effort::High)),
            ..Default::default()
        },
        ..Default::default()
    };
    let head = Event::Head {
        next: 0,
        glance: Box::new(Glance {
            profile: "dev".into(),
            effort: Some(Effort::High),
            ..Glance::default()
        }),
        status: None,
        runtime,
        catchup: Vec::new(),
    };
    let answer = page.down(&event(SESSION, head));
    assert_eq!(
        answer["state"]["settings"],
        json!({
            "profile": {"now": "dev"},
            "effort": {"now": "high"},
            "efforts": ["default", "none", "minimal", "low", "medium", "high", "xhigh", "max"],
        })
    );

    // No session shown: no session's settings are said.
    let away = page.act(json!({"type": "select", "session": null}));
    assert!(away["state"].get("settings").is_none());

    // Every label a control offers is one `run effort` takes, and the
    // effort the session will run at is no change: it sends nothing.
    page.act(json!({"type": "select", "session": SESSION}));
    for effort in Effort::ALL {
        let label = effort.label();
        let answer = run(&mut page, "effort", Some(label));
        let set = sent(&answer, "set");
        let expected = usize::from(effort != Effort::High);
        assert_eq!(set.len(), expected, "{label}");
        assert_eq!(Effort::parse(label), Some(effort), "{label}");

        if let Some(set) = set.first() {
            assert_eq!(set["effort"], label, "{label}");
        }
    }
}

#[test]
fn the_profiles_are_read_on_every_connection_without_asking_a_question() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));

    // The greeting alone is not a connection to read anything over.
    let greeted = page.down(&hello());
    assert!(sent(&greeted, "profiles").is_empty());

    // The list makes it one, and the profiles are read unasked.
    let listed = page.down(&briefs(vec![brief(SESSION)]));
    let read = sent(&listed, "profiles");
    assert_eq!(read.len(), 1);
    let tag = read[0]["tag"].as_u64().expect("a tag");

    // The background answer fills the list and asks the person nothing.
    let filled = page.down(&Down::Profiles {
        tag,
        profiles: vec![Offer::named("default"), Offer::named("fast")],
    });
    assert!(filled.get("ask").is_none());
    assert_eq!(filled["state"]["profiles"], json!(["default", "fast"]));

    // The command is a question, and its own reply is what is asked.
    page.act(json!({"type": "select", "session": SESSION}));
    let asked = run(&mut page, "profile", None);
    assert!(asked.get("ask").is_none());
    let tag = sent(&asked, "profiles")[0]["tag"].as_u64().expect("a tag");
    let listed = page.down(&Down::Profiles {
        tag,
        profiles: vec![Offer::named("default")],
    });
    assert_eq!(listed["ask"]["name"], "profile");
    assert_eq!(listed["state"]["profiles"], json!(["default"]));

    // Another connection reads them again, and its answer asks nothing.
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    let again = page.down(&briefs(vec![brief(SESSION)]));
    let read = sent(&again, "profiles");
    assert_eq!(read.len(), 1, "one read for each connection");
    let tag = read[0]["tag"].as_u64().expect("a tag");
    let filled = page.down(&Down::Profiles {
        tag,
        profiles: vec![Offer::named("fast")],
    });
    assert!(filled.get("ask").is_none());
    assert_eq!(filled["state"]["profiles"], json!(["fast"]));
}

#[test]
fn an_uploaded_file_is_attached_detached_and_sent_with_the_prompt() {
    let mut page = page([started(1)]);
    let image = uploaded("a", "shot.png", UploadedKind::Media, 4096);
    let notes = uploaded("b", "notes.txt", UploadedKind::Text, 12);

    let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": "shot.png"}));
    let tag = answer["upload_tag"]
        .as_u64()
        .expect("a tag to upload under");
    assert_eq!(answer["state"]["uploading"], json!(true));

    let answer = page.down(&Down::Uploaded {
        tag,
        session: SESSION.into(),
        file: image.clone(),
    });
    assert!(answer["state"].get("uploading").is_none());
    assert_eq!(
        answer["state"]["attachments"],
        json!([{"slot": 1, "id": "a".repeat(64), "name": "shot.png", "kind": "media", "bytes": 4096}])
    );

    let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": "notes.txt"}));
    let tag = answer["upload_tag"]
        .as_u64()
        .expect("a tag to upload under");
    let answer = page.down(&Down::Uploaded {
        tag,
        session: SESSION.into(),
        file: notes.clone(),
    });
    assert_eq!(answer["state"]["attachments"][1]["slot"], json!(2));
    assert_eq!(answer["state"]["attachments"][1]["kind"], "text");
    assert_eq!(answer["state"]["attachments"][1]["bytes"], json!(12));

    // The person takes the image back out: the prompt carries the notes alone.
    let answer = page.act(json!({"type": "detach", "session": SESSION, "slot": 1, "id": image.id}));
    assert_eq!(
        answer["state"]["attachments"],
        json!([{"slot": 2, "id": "b".repeat(64), "name": "notes.txt", "kind": "text", "bytes": 12}])
    );

    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "read this"}));
    let prompt = sent(&answer, "prompt");
    assert_eq!(
        prompt[0]["files"],
        json!([{"id": "b".repeat(64), "name": "notes.txt"}])
    );
    assert!(
        answer["state"].get("attachments").is_none(),
        "the prompt took them"
    );
}

#[test]
fn a_prompt_refused_for_its_words_keeps_the_files_the_person_attached() {
    use lh_core::conversation::PROMPT_LIMIT;

    let mut page = page([started(1)]);
    let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": "shot.png"}));
    let tag = answer["upload_tag"]
        .as_u64()
        .expect("a tag to upload under");
    page.down(&Down::Uploaded {
        tag,
        session: SESSION.into(),
        file: uploaded("a", "shot.png", UploadedKind::Media, 10),
    });

    // Too many words: nothing is sent, and the file is still the person's.
    let long = "x".repeat(PROMPT_LIMIT + 1);
    let oversized = page.act(json!({"type": "send", "session": SESSION, "text": long}));
    assert!(sent(&oversized, "prompt").is_empty());
    assert_eq!(
        notice_of(&oversized),
        "not sent: it is longer than a prompt may be"
    );
    assert_eq!(oversized["state"]["attachments"][0]["name"], "shot.png");

    // Media-only prompt (blank text with attached file) is allowed and takes the file.
    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "  "}));
    assert_eq!(sent(&answer, "prompt").len(), 1);
    assert_eq!(sent(&answer, "prompt")[0]["text"], "");
    assert_eq!(sent(&answer, "prompt")[0]["files"][0]["name"], "shot.png");
    assert!(answer["state"].get("attachments").is_none());

    // Blank text with no files attached is still refused.
    let empty = page.act(json!({"type": "send", "session": SESSION, "text": "  "}));
    assert!(sent(&empty, "prompt").is_empty());
    assert_eq!(notice_of(&empty), "not sent: nothing was written");
}

#[test]
fn a_prompt_waits_for_a_file_that_is_still_arriving() {
    let mut page = page([started(1)]);
    let image = uploaded("a", "shot.png", UploadedKind::Media, 10);

    let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": "shot.png"}));
    let tag = answer["upload_tag"]
        .as_u64()
        .expect("a tag to upload under");

    let refused = page.act(json!({"type": "send", "session": SESSION, "text": "look"}));
    assert!(sent(&refused, "prompt").is_empty());
    assert_eq!(notice_of(&refused), "not sent: a file is still arriving");
    assert_eq!(
        refused["submitted"],
        json!(false),
        "the draft is still there"
    );

    // The file arrives, and the same prompt goes with it.
    let answer = page.down(&Down::Uploaded {
        tag,
        session: SESSION.into(),
        file: image,
    });
    assert_eq!(answer["state"]["attachments"][0]["name"], "shot.png");

    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "look"}));
    assert_eq!(sent(&answer, "prompt").len(), 1);
    assert_eq!(sent(&answer, "prompt")[0]["files"][0]["name"], "shot.png");
}

#[test]
fn at_most_the_limit_of_files_is_attached_to_one_session() {
    use lh_core::media::FILES_LIMIT;

    let mut page = page([started(1)]);
    let mut tags = Vec::new();

    for at in 0..FILES_LIMIT {
        let name = format!("f{at}.png");
        let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": name}));
        tags.push(
            answer["upload_tag"]
                .as_u64()
                .expect("a tag to upload under"),
        );
    }

    let refused = page.act(json!({
        "type": "start_upload",
        "session": SESSION,
        "name": "one-too-many.png",
    }));
    assert!(refused.get("upload_tag").is_none());
    assert_eq!(notice_of(&refused), "at most 16 files can be attached");

    // One that arrived is one the prompt holds: still as many as a prompt
    // takes, and no room for another.
    let id = "c".repeat(64);
    let answer = page.down(&Down::Uploaded {
        tag: tags[0],
        session: SESSION.into(),
        file: uploaded("c", "f0.png", UploadedKind::Media, 1),
    });
    assert_eq!(answer["state"]["attachments"].as_array().unwrap().len(), 1);
    let still = page.act(json!({
        "type": "start_upload",
        "session": SESSION,
        "name": "still-too-many.png",
    }));
    assert!(still.get("upload_tag").is_none());

    // Taking one out makes room for the next.
    page.act(json!({"type": "detach", "session": SESSION, "id": id}));
    let allowed = page.act(json!({"type": "start_upload", "session": SESSION, "name": "room.png"}));
    assert!(allowed.get("upload_tag").is_some());
    assert_eq!(allowed["state"]["uploading"], json!(true));
}

#[test]
fn an_upload_refused_by_the_owner_is_no_prompt_returned_to_the_draft() {
    use lh_client::protocol::WireError;

    let mut page = page([started(1)]);
    let sent_prompt = page.act(json!({"type": "send", "session": SESSION, "text": "hello"}));
    let prompt = sent(&sent_prompt, "prompt")[0]["tag"]
        .as_u64()
        .expect("a tag");

    let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": "shot.png"}));
    let tag = answer["upload_tag"]
        .as_u64()
        .expect("a tag to upload under");

    let failed = page.down(&Down::Failed {
        tag,
        error: WireError::new("UploadFailed", "no room on disk", None),
    });
    assert_eq!(notice_of(&failed), "shot.png: no room on disk");
    assert!(
        failed["refused"].is_null(),
        "a file that failed is no prompt to send again"
    );
    assert_eq!(
        failed["state"]["pending"]["session"], SESSION,
        "the prompt in the air is untouched"
    );
    assert!(failed["state"].get("attachments").is_none());
    assert!(failed["state"].get("uploading").is_none());

    // The prompt it was written beside still settles by its own tag.
    let settled = page.down(&Down::Done { tag: prompt });
    assert!(settled["state"]["pending"].is_null());
}

#[test]
fn an_upload_lands_on_its_own_session_even_when_another_is_shown() {
    let mut page = among(&["other"]);
    let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": "shot.png"}));
    let tag = answer["upload_tag"]
        .as_u64()
        .expect("a tag to upload under");

    page.act(json!({"type": "select", "session": "other"}));
    let answer = page.down(&Down::Uploaded {
        tag,
        session: SESSION.into(),
        file: uploaded("a", "shot.png", UploadedKind::Media, 10),
    });
    assert_eq!(answer["state"]["selected"], "other");
    assert!(
        answer["state"].get("attachments").is_none(),
        "another session's file is not this one's"
    );

    let back = page.act(json!({"type": "select", "session": SESSION}));
    assert_eq!(back["state"]["selected"], SESSION);
    assert_eq!(back["state"]["attachments"][0]["name"], "shot.png");
}

#[test]
fn a_session_that_leaves_takes_its_files_with_it() {
    let mut page = page([started(1)]);
    let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": "shot.png"}));
    let tag = answer["upload_tag"]
        .as_u64()
        .expect("a tag to upload under");

    let gone = page.down(&Down::Deleted {
        sessions: vec![SESSION.into()],
    });
    assert_eq!(notice_of(&gone), "not sent: the session is gone");

    // The file arriving after the session went is nothing to keep.
    let late = page.down(&Down::Uploaded {
        tag,
        session: SESSION.into(),
        file: uploaded("a", "shot.png", UploadedKind::Media, 10),
    });
    assert!(late["state"].get("attachments").is_none());

    // The same for one the person had already attached: the list holds no
    // session to send it to, and what was not sent is said.
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));
    let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": "shot.png"}));
    let tag = answer["upload_tag"]
        .as_u64()
        .expect("a tag to upload under");
    let attached = page.down(&Down::Uploaded {
        tag,
        session: SESSION.into(),
        file: uploaded("b", "shot.png", UploadedKind::Media, 10),
    });
    assert_eq!(attached["state"]["attachments"][0]["name"], "shot.png");

    let gone = page.down(&Down::Deleted {
        sessions: vec![SESSION.into()],
    });
    assert_eq!(notice_of(&gone), "not sent: the session is gone");

    // Back in the list, the session holds none of what was not sent.
    page.down(&briefs(vec![brief(SESSION)]));
    let back = page.act(json!({"type": "select", "session": SESSION}));
    assert!(back["state"].get("attachments").is_none());
}

#[test]
fn a_connection_that_went_forgets_the_files_it_was_carrying() {
    let mut page = page([started(1)]);
    let answer = page.act(json!({"type": "start_upload", "session": SESSION, "name": "shot.png"}));
    let tag = answer["upload_tag"]
        .as_u64()
        .expect("a tag to upload under");

    let lost = page.act(json!({"type": "lost"}));
    assert!(lost["state"].get("uploading").is_none());

    // A new connection will not answer a file the old one was carrying, and
    // a prompt is free to go without waiting for it.
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.down(&head_of(SESSION, 0));
    let late = page.down(&Down::Uploaded {
        tag,
        session: SESSION.into(),
        file: uploaded("a", "shot.png", UploadedKind::Media, 10),
    });
    assert!(late["state"].get("attachments").is_none());

    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "look"}));
    assert_eq!(sent(&answer, "prompt").len(), 1);
    assert!(sent(&answer, "prompt")[0].get("files").is_none());
}

#[test]
fn a_cancelled_upload_releases_the_slot_so_sending_unblocks() {
    let mut page = page([started(1)]);
    let start = page.act(json!({"type": "start_upload", "session": SESSION, "name": "shot.png"}));
    let tag = start["upload_tag"].as_u64().expect("a tag to upload under");
    assert_eq!(start["state"]["uploading"], true);

    let blocked = page.act(json!({"type": "send", "session": SESSION, "text": "look"}));
    assert_eq!(notice_of(&blocked), "not sent: a file is still arriving");
    assert!(sent(&blocked, "prompt").is_empty());

    let cancelled = page.act(json!({"type": "cancel_upload", "tag": tag}));
    assert!(cancelled["state"].get("uploading").is_none());

    // Idempotent when called again.
    let again = page.act(json!({"type": "cancel_upload", "tag": tag}));
    assert!(again["state"].get("uploading").is_none());

    let answer = page.act(json!({"type": "send", "session": SESSION, "text": "look"}));
    assert_eq!(sent(&answer, "prompt").len(), 1);
}

#[test]
fn a_refused_prompt_restores_its_attached_files_in_order() {
    use lh_client::protocol::WireError;

    let mut page = page([started(1)]);
    for (hex, name) in [("a", "first.png"), ("b", "second.png")] {
        let start = page.act(json!({"type": "start_upload", "session": SESSION, "name": name}));
        let tag = start["upload_tag"].as_u64().expect("upload tag");
        page.down(&Down::Uploaded {
            tag,
            session: SESSION.into(),
            file: uploaded(hex, name, UploadedKind::Media, 10),
        });
    }

    let sent_prompt = page.act(json!({"type": "send", "session": SESSION, "text": "compare"}));
    assert!(sent_prompt["state"].get("attachments").is_none());
    let prompt_tag = sent(&sent_prompt, "prompt")[0]["tag"]
        .as_u64()
        .expect("prompt tag");

    let refused = page.down(&Down::Failed {
        tag: prompt_tag,
        error: WireError::new("UnsupportedMedia", "this model does not read images", None),
    });
    assert_eq!(
        refused["refused"],
        json!({"session": SESSION, "text": "compare"})
    );
    let names: Vec<_> = refused["state"]["attachments"]
        .as_array()
        .expect("restored attachments")
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["first.png", "second.png"]);
}

#[test]
fn a_withdrawn_prompt_restores_both_text_and_attached_files() {
    use lh_core::media::{Kind, Media};

    let mut page = Page::new();
    let mut item = accepted(CLIENT, 9, "check this");
    item.files.push(
        Media::new(
            Kind::Png,
            2048,
            Some((100, 100)),
            lh_core::value::Id::try_from("c".repeat(64)).unwrap(),
        )
        .unwrap()
        .named("screen.png".into())
        .unwrap(),
    );
    let mut glance = Glance::default();
    glance.queue.push(item);
    reach_head(&mut page, glance, Some(status_of(Phase::Thinking)));

    let withdraw = run(&mut page, "withdraw", None);
    assert_eq!(sent(&withdraw, "withdraw")[0]["inputs"], json!([9]));

    let answer = page.down(&record(0, Record::Withdrawn { inputs: vec![9] }));
    assert_eq!(
        answer["returned"],
        json!({"session": SESSION, "text": "check this", "why": "withdrawn"})
    );
    assert_eq!(
        answer["state"]["attachments"],
        json!([{
            "slot": 1,
            "id": "c".repeat(64),
            "name": "screen.png",
            "kind": "media",
            "bytes": 2048,
        }])
    );
}

#[test]
fn detaching_a_duplicate_file_by_slot_keeps_the_other_copy() {
    let mut page = page([started(1)]);
    for name in ["shot.png", "shot-2.png"] {
        let start = page.act(json!({"type": "start_upload", "session": SESSION, "name": name}));
        let tag = start["upload_tag"].as_u64().expect("upload tag");
        page.down(&Down::Uploaded {
            tag,
            session: SESSION.into(),
            file: uploaded("a", name, UploadedKind::Media, 100),
        });
    }

    // Detaching slot 2 leaves slot 1 intact even though both share the same SHA-256 id.
    let after = page.act(json!({"type": "detach", "session": SESSION, "slot": 2}));
    let attachments = after["state"]["attachments"].as_array().unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0]["slot"], json!(1));
    assert_eq!(attachments[0]["name"], "shot.png");
}

#[test]
fn a_connection_lost_keeps_staged_attachments_and_drops_in_flight() {
    let mut page = page([started(1)]);
    let start1 = page.act(json!({"type": "start_upload", "session": SESSION, "name": "done.png"}));
    let tag1 = start1["upload_tag"].as_u64().expect("upload tag");
    page.down(&Down::Uploaded {
        tag: tag1,
        session: SESSION.into(),
        file: uploaded("a", "done.png", UploadedKind::Media, 50),
    });

    let _start2 = page.act(json!({"type": "start_upload", "session": SESSION, "name": "mid.png"}));
    let lost = page.act(json!({"type": "lost"}));
    assert!(lost["state"].get("uploading").is_none());
    let attachments = lost["state"]["attachments"].as_array().unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0]["name"], "done.png");
}

#[test]
fn a_new_session_is_made_of_the_profile_and_effort_chosen_before_it() {
    let mut page = Page::new();
    let answers = [
        page.act(json!({"type": "connect", "client": CLIENT})),
        page.down(&hello()),
        page.down(&briefs(vec![brief(SESSION)])),
    ];
    let read = answers.iter().flat_map(|answer| sent(answer, "profiles"));
    let read: Vec<_> = read.collect();
    assert_eq!(read.len(), 1, "the profiles are read once on connecting");
    let tag = read[0]["tag"].as_u64().unwrap();

    // With no session shown, the chip says what the next send makes: the
    // owner's default, which it lists first, at its own effort, offering
    // only the efforts it allows, with the window its session will have.
    let main = Offer {
        shells: vec!["shell".into()],
        moving_shells: Some(Vec::new()),
        name: "main".into(),
        efforts: Some(vec![Effort::Low, Effort::Medium, Effort::High]),
        effort: Some(Effort::Medium),
        context_tokens: Some(200_000),
    };
    let fast = Offer {
        shells: vec!["shell".into()],
        moving_shells: Some(Vec::new()),
        name: "fast".into(),
        efforts: Some(vec![Effort::Minimal, Effort::High]),
        effort: None,
        context_tokens: Some(32_000),
    };
    let answer = page.down(&Down::Profiles {
        tag,
        profiles: vec![main, fast],
    });
    let state = &answer["state"];
    assert_eq!(state["settings"]["profile"]["now"], "main");
    assert_eq!(state["settings"]["effort"]["now"], "medium");
    // A session not made has shells to name, and no directory of its own:
    // the owner reads the profile's own where when it makes one.
    assert_eq!(
        state["settings"]["shells"],
        json!([{"name": "shell", "moves": false}])
    );
    assert_eq!(
        state["settings"]["efforts"],
        json!(["low", "medium", "high"])
    );
    assert_eq!(state["context"], "0/200k");
    assert_eq!(state["context_percent"], 0);

    let asked = run(&mut page, "effort", None);
    assert_eq!(
        asked["ask"]["choices"],
        json!([["low", "low"], ["medium · now", "medium"], ["high", "high"]])
    );
    let refused = run(&mut page, "effort", Some("max"));
    assert_eq!(notice_of(&refused), "main takes no effort max");
    let chosen = run(&mut page, "effort", Some("low"));
    assert_eq!(chosen["state"]["settings"]["effort"]["now"], "low");

    let asked = run(&mut page, "profile", None);
    assert_eq!(
        asked["ask"]["choices"],
        json!([["main · now", "main"], ["fast", "fast"]])
    );

    // An effort the next profile does not allow goes with the change.
    let chosen = run(&mut page, "profile", Some("fast"));
    let state = &chosen["state"];
    assert_eq!(state["settings"]["profile"]["now"], "fast");
    assert_eq!(state["settings"]["effort"]["now"], Value::Null);
    assert_eq!(state["settings"]["efforts"], json!(["minimal", "high"]));
    assert_eq!(state["context"], "0/32k");
    let chosen = run(&mut page, "effort", Some("high"));
    assert_eq!(chosen["state"]["settings"]["effort"]["now"], "high");
    let refused = run(&mut page, "profile", Some("none such"));
    assert_eq!(notice_of(&refused), "there is no profile none such");

    let answer = page.act(json!({"type": "create"}));
    let create = sent(&answer, "create");
    assert_eq!(create[0]["profile"], "fast");
    let tag = create[0]["tag"].as_u64().unwrap();

    // It goes with the making, so the session is never at another first; and
    // the next new session begins on what was last chosen here.
    assert_eq!(create[0]["effort"], "high");
    let answer = page.down(&Down::Created {
        tag,
        session: "made".into(),
    });
    assert_eq!(sent(&answer, "set").len(), 0);

    let answer = page.act(json!({"type": "select", "session": null}));
    assert_eq!(answer["state"]["settings"]["profile"]["now"], "fast");
    assert_eq!(answer["state"]["settings"]["effort"]["now"], "high");
}

#[test]
fn the_page_is_told_which_commands_cannot_act_before_a_session_exists() {
    use lh_core::model::Effort;

    // Nothing of the owner is read yet, so no command about it is inert. The
    // one fact a page has of itself is that no session was shown before.
    let mut page = Page::new();
    let read = [
        page.act(json!({"type": "connect", "client": CLIENT})),
        page.down(&hello()),
        page.down(&briefs(vec![brief(SESSION)])),
    ];
    assert_eq!(read[0]["state"]["inert"], json!(["before"]));
    let asked: Vec<_> = read
        .iter()
        .flat_map(|answer| sent(answer, "profiles"))
        .collect();
    let tag = asked[0]["tag"].as_u64().unwrap();

    // One profile, one effort and a shell that takes no target: no command
    // about them could change anything the next send makes.
    let only = Offer {
        name: "main".into(),
        efforts: Some(vec![Effort::High]),
        effort: Some(Effort::High),
        context_tokens: None,
        shells: vec!["box".into()],
        moving_shells: Some(Vec::new()),
    };
    let answer = page.down(&Down::Profiles {
        tag,
        profiles: vec![only.clone()],
    });
    assert_eq!(
        answer["state"]["inert"],
        json!(["effort", "profile", "shell", "before"])
    );

    // Another of each is a choice, and the commands stand.
    let mut other = only.clone();
    other.name = "work".into();
    other.efforts = Some(vec![Effort::Low, Effort::High]);
    other.moving_shells = Some(vec!["box".into()]);
    // Another profile is one to choose; the effort and the shell are still
    // the default profile's, which offers one of each.
    let mut page = offered(vec![only, other]);
    let answer = page.act(json!({"type": "select", "session": null}));
    assert_eq!(
        answer["state"]["inert"],
        json!(["effort", "shell", "before"])
    );
}

/// The names of the commands an answer says cannot act.
fn inert(answer: &Value) -> Vec<&str> {
    let named = answer["state"]["inert"].as_array().expect("inert always");

    named
        .iter()
        .map(|name| name.as_str().expect("a name"))
        .collect()
}

#[test]
fn a_session_that_cannot_act_says_which_commands_are_inert() {
    let mut page = Page::new();
    let glance = Glance {
        profile: "p".into(),
        model: "m".into(),
        ..Glance::default()
    };
    let answer = reach_head(&mut page, glance, None);
    let names = inert(&answer);

    for name in [
        "stop", "warm", "withdraw", "compact", "timeline", "shell", "mcp", "before",
    ] {
        assert!(names.contains(&name), "{name} is not inert: {names:?}");
    }

    // A command no fact speaks of is always offered; the sub-agent settings
    // can always change, even with no agent profile held.
    for name in ["edit", "name", "new", "zoom", "recall", "agent"] {
        assert!(!names.contains(&name), "{name} is inert: {names:?}");
    }
}

#[test]
fn a_session_that_can_act_says_no_command_is_inert() {
    let mut page = Page::new();
    reach_online(&mut page);
    page.act(json!({"type": "select", "session": SESSION}));
    let answer = page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(Glance {
                profile: "p".into(),
                model: "m".into(),
                shells: vec![shell("shell", "/home")],
                queue: vec![accepted(CLIENT, 1, "wait")],
                ..Glance::default()
            }),
            status: Some(status_of(Phase::Generating)),
            runtime: lh_client::protocol::Runtime {
                can_continue: true,
                can_compact: true,
                can_warm: Some(true),
                moving_shells: Some(vec!["shell".into()]),
                ..Default::default()
            },
            catchup: Vec::new(),
        },
    ));

    let names = inert(&answer);
    for name in [
        "stop", "warm", "withdraw", "compact", "shell", "profile", "effort",
    ] {
        assert!(!names.contains(&name), "{name} is inert: {names:?}");
    }
}

#[test]
fn the_page_says_whether_the_profile_s_files_were_read() {
    use lh_client::protocol::Loadable;

    let mut page = Page::new();
    let glance = Glance {
        profile: "dev".into(),
        ..Glance::default()
    };
    let head = reach_head(&mut page, glance, None);
    assert_eq!(head["state"]["loadable_known"], false);

    // Read, and empty: the profile has none, rather than not having said.
    let tag = sent(&head, "loadable")[0]["tag"].as_u64().unwrap();
    let listed = page.down(&Down::Loadable {
        tag,
        files: Vec::<Loadable>::new(),
    });
    assert_eq!(listed["state"]["loadable_known"], true);
    assert_eq!(listed["state"]["loadable"], json!([]));
}

#[test]
fn a_shell_says_whether_a_where_moves_it() {
    let glance = Glance {
        profile: "p".into(),
        model: "m".into(),
        shells: vec![shell("shell", "/home"), shell("db", "/srv")],
        ..Glance::default()
    };

    let mut page = Page::new();
    reach_online(&mut page);
    page.act(json!({"type": "select", "session": SESSION}));
    let answer = page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(glance),
            status: None,
            runtime: lh_client::protocol::Runtime {
                moving_shells: Some(vec!["db".into()]),
                ..Default::default()
            },
            catchup: Vec::new(),
        },
    ));

    let shells = answer["state"]["settings"]["shells"].as_array().unwrap();
    assert_eq!(shells[0]["moves"], false, "{shells:?}");
    assert_eq!(shells[1]["moves"], true, "{shells:?}");
}

#[test]
fn a_profile_not_read_says_a_where_may_move_its_shells() {
    // A profile the owner could not read: nothing is known of what its shells
    // take, so the command is offered.
    let unread = Offer {
        name: "thin".into(),
        efforts: None,
        effort: None,
        context_tokens: None,
        shells: vec!["box".into()],
        moving_shells: None,
    };

    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    let answer = page.down(&Down::Profiles {
        tag: 1,
        profiles: vec![unread],
    });

    let shells = answer["state"]["settings"]["shells"].as_array().unwrap();
    assert_eq!(shells[0]["moves"], true, "{shells:?}");
}

#[test]
fn an_owner_that_does_not_state_a_fact_leaves_the_command_offered() {
    use lh_client::protocol::{Offer, Runtime};

    // A profile whose offer predates `moving_shells`: nothing is known of
    // what its shells take, so `shell` is not inert.
    let unread: Offer = serde_json::from_value(json!({
        "name": "thin",
        "shells": ["box"],
    }))
    .unwrap();
    assert_eq!(unread.moving_shells, None);

    let mut page = Page::new();
    let read = [
        page.act(json!({"type": "connect", "client": CLIENT})),
        page.down(&hello()),
        page.down(&briefs(vec![brief(SESSION)])),
    ];
    let asked: Vec<_> = read
        .iter()
        .flat_map(|answer| sent(answer, "profiles"))
        .collect();
    let tag = asked[0]["tag"].as_u64().unwrap();
    let answer = page.down(&Down::Profiles {
        tag,
        profiles: vec![unread],
    });
    assert!(!inert(&answer).contains(&"shell"));

    // A session whose runtime predates both facts: `warm` and `shell` are
    // offered rather than read as "cannot".
    let runtime: Runtime = serde_json::from_value(json!({
        "can_continue": false,
        "can_compact": false,
        "defers_settings": false,
        "pending_settings": false,
    }))
    .unwrap();
    assert_eq!(runtime.can_warm, None);
    assert_eq!(runtime.moving_shells, None);

    let mut page = Page::new();
    reach_online(&mut page);
    page.act(json!({"type": "select", "session": SESSION}));
    let answer = page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(Glance {
                profile: "p".into(),
                model: "m".into(),
                shells: vec![shell("shell", "/home")],
                ..Glance::default()
            }),
            status: None,
            runtime,
            catchup: Vec::new(),
        },
    ));

    let names = inert(&answer);
    assert!(!names.contains(&"warm"), "{names:?}");
    assert!(!names.contains(&"shell"), "{names:?}");
    let shells = answer["state"]["settings"]["shells"].as_array().unwrap();
    assert_eq!(shells[0]["moves"], true, "{shells:?}");
}

#[test]
fn an_effort_staged_for_the_next_request_is_what_a_choice_compares_with() {
    use lh_client::protocol::{PendingGlance, Runtime};

    let mut page = Page::new();
    reach_online(&mut page);
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(Glance {
                profile: "p".into(),
                model: "m".into(),
                effort: Some(Effort::High),
                ..Glance::default()
            }),
            status: None,
            runtime: Runtime {
                efforts: Some(vec![Effort::Low, Effort::High]),
                defers_settings: true,
                pending_settings: true,
                pending: PendingGlance {
                    effort: Some(Some(Effort::Low)),
                    ..PendingGlance::default()
                },
                ..Default::default()
            },
            catchup: Vec::new(),
        },
    ));

    // The effort staged for the next request: choosing it again is no change.
    let answer = run(&mut page, "effort", Some("low"));
    assert!(lines(&answer).is_empty(), "{answer}");

    // The effort in force: choosing it takes the staged change back.
    let answer = run(&mut page, "effort", Some("high"));
    assert_eq!(sent(&answer, "set")[0]["effort"], "high");
}

/// What the page typed is kept by the owner, beside the session, and what
/// another connection saved is told to the page once.
#[test]
fn a_draft_is_saved_to_the_owner_and_another_connections_is_told_once() {
    let mut page = page([]);

    // A caret the page counts in the units its fields do: after the arrow is
    // three bytes into the text the owner keeps.
    let answer = page.act(json!({
        "type": "draft",
        "session": SESSION,
        "text": "➡ then",
        "caret": 1,
        "from": 0,
    }));
    let saved = sent(&answer, "draft");
    assert_eq!(saved.len(), 1, "{answer}");
    assert_eq!(saved[0]["session"], SESSION);
    assert_eq!(saved[0]["text"], "➡ then");
    assert_eq!(saved[0]["caret"], 3, "bytes, where the owner counts them");
    assert_eq!(saved[0]["from"], 0, "written from the draft it knew");

    // The same text again is another save, from the revision the owner named.
    let again = page.act(json!({
        "type": "draft",
        "session": SESSION,
        "text": "➡ then",
        "caret": 0,
        "from": 1,
    }));
    assert_eq!(sent(&again, "draft")[0]["from"], 1);

    // This page's own echo is the answer to its save: what the owner holds,
    // at the revision it holds it under.
    let echo = page.down(&event(
        SESSION,
        Event::Draft {
            text: "➡ then".into(),
            caret: 3,
            revision: 2,
            by: CLIENT.into(),
        },
    ));
    assert_eq!(
        echo["drafts"],
        json!([{"session": SESSION, "text": "➡ then", "caret": 1,
                "revision": 2, "own": true}]),
        "its own save, answered"
    );

    // Another connection's is the page's to take, or to say it could not.
    let other = page.down(&event(
        SESSION,
        Event::Draft {
            text: "➡ then, and more".into(),
            caret: 3,
            revision: 3,
            by: "fedcba9876543210".into(),
        },
    ));
    assert_eq!(
        other["drafts"],
        json!([{"session": SESSION, "text": "➡ then, and more", "caret": 1,
                "revision": 3, "own": false}]),
        "the caret comes back in the units the page counts"
    );

    // Said once: the next exchange carries no draft, since a page that took
    // it has it.
    let next = page.act(json!({"type": "sight", "now_ms": 1.0}));
    assert_eq!(next["drafts"], json!([]));
}

/// The answer to this page's own save is delivered whatever the page is
/// showing: the page that typed it may have gone on to another session, and
/// what the owner holds is its bookkeeping, not its screen.
#[test]
fn the_answer_to_a_save_is_told_even_for_a_session_not_shown() {
    let mut page = page([told("first")]);
    let saved = page.act(json!({
        "type": "draft",
        "session": SESSION,
        "text": "kept elsewhere",
        "caret": 0,
        "from": 0,
    }));
    let tag = sent(&saved, "draft")[0]["tag"].as_u64().expect("a tag");

    // Another session takes the screen before the answer comes.
    page.act(json!({"type": "select", "session": "other"}));
    page.down(&head_of("other", 0));

    let answer = page.down(&event(
        SESSION,
        Event::Draft {
            text: "kept elsewhere".into(),
            caret: 0,
            revision: 1,
            by: CLIENT.into(),
        },
    ));

    assert_eq!(
        answer["drafts"],
        json!([{"session": SESSION, "text": "kept elsewhere", "caret": 0,
                "revision": 1, "own": true}]),
        "its own save, answered ({tag})"
    );
    let next = page.act(json!({"type": "sight", "now_ms": 1.0}));
    assert_eq!(next["drafts"], json!([]), "said once");
}

/// A save written from another draft is answered with the one the owner
/// holds, which the page joins with its own: no text of anyone's is replaced.
#[test]
fn a_save_from_another_draft_comes_back_to_be_joined() {
    let mut page = page([]);
    let answer = page.act(json!({
        "type": "draft",
        "session": SESSION,
        "text": "theirs",
        "caret": 6,
        "from": 0,
    }));
    assert_eq!(sent(&answer, "draft")[0]["from"], 0);

    let said = page.down(&Down::DraftConflict {
        session: SESSION.into(),
        text: "➡ mine".into(),
        caret: 3,
        revision: 4,
    });

    // The draft held, and the revision a join is saved from: the page puts
    // its own text after it rather than over it.
    assert_eq!(
        said["conflicts"],
        json!([{"session": SESSION, "text": "➡ mine", "caret": 1, "revision": 4}]),
        "the caret comes back in the units the page counts"
    );
    let next = page.act(json!({"type": "sight", "now_ms": 1.0}));
    assert_eq!(next["conflicts"], json!([]), "said once");
}

/// A save the owner did not keep is said, and the page is told to save what
/// is typed again: nothing is left only in the page.
#[test]
fn a_save_the_owner_did_not_keep_is_said_and_asked_for_again() {
    let mut page = page([]);
    let answer = page.act(json!({
        "type": "draft",
        "session": SESSION,
        "text": "kept nowhere",
        "caret": 0,
        "from": 0,
    }));
    let tag = sent(&answer, "draft")[0]["tag"].as_u64().expect("a tag");

    let said = page.down(&Down::Failed {
        tag,
        error: lh_client::protocol::WireError::code("DraftUnwritable"),
    });
    assert_eq!(said["draft_failed"], json!([SESSION]));
    assert!(notice_of(&said).starts_with("draft not saved"), "{said}");
    let next = page.act(json!({"type": "sight", "now_ms": 1.0}));
    assert_eq!(next["draft_failed"], json!([]), "said once");
}

#[test]
fn a_draft_is_not_saved_with_no_connection_and_one_too_long_is_refused() {
    let mut offline = Page::new();
    let answer = offline.act(json!({
        "type": "draft",
        "session": SESSION,
        "text": "held here",
        "caret": 0,
        "from": 0,
    }));
    assert!(sent(&answer, "draft").is_empty(), "{answer}");
    assert_eq!(notice_of(&answer), "");

    let mut page = page([]);
    let long = "x".repeat(lh_core::conversation::PROMPT_LIMIT + 1);
    let answer = page.act(json!({
        "type": "draft",
        "session": SESSION,
        "text": long,
        "caret": 0,
        "from": 0,
    }));
    assert!(sent(&answer, "draft").is_empty(), "nothing is sent");
    assert!(notice_of(&answer).starts_with("not saved"), "{answer}");
}

#[test]
fn a_prompt_the_owner_recalls_is_said_to_be_there_and_one_past_it_is_not() {
    let records = || {
        [
            started(1),
            told("first prompt"),
            said("an answer"),
            done(1),
            started(2),
            told("second prompt"),
        ]
    };
    // What the owner's recall is asked and answers, and the rewind that
    // follows: what the prompt given back is said to be in.
    let recalling = |prompts: &[&str]| {
        let mut page = page(records());
        let recall = sent(&run(&mut page, "recall", None), "recall")[0]["tag"]
            .as_u64()
            .expect("a tag for recall");
        let prompts = prompts
            .iter()
            .map(|prompt| lh_client::protocol::Recalled::sent(*prompt))
            .collect();
        page.down(&Down::Recall {
            tag: recall,
            prompts,
        });

        let rewound = run(&mut page, "timeline", Some(&format!("{SESSION}:5!")));
        assert_eq!(sent(&rewound, "rewind")[0]["to"], 5);
        let back = page.down(&record(7, record_of(json!({"type": "rewind", "to": 5}))));

        back["returned"]["recalled"].clone()
    };

    // The prompt the rewind gives back is one the owner recalls: it is in the
    // person's hands there, and the page says so rather than taking the draft
    // again.
    assert_eq!(recalling(&["second prompt"]), json!(true));

    // One past the window the owner sent is nowhere else, and says so.
    assert_eq!(recalling(&["something else"]), json!(false));
}

#[test]
fn a_plan_reading_is_in_the_header_and_absent_where_there_is_none() {
    use lh_client::protocol::Runtime;
    use lh_core::limits::{Limits, Window};

    let runtime = |limits| Runtime {
        context_used: Some(12_000),
        context_tokens: Some(200_000),
        limits,
        ..Runtime::default()
    };
    let headed = |runtime| Event::Head {
        next: 0,
        glance: Box::new(Glance {
            profile: "dev".into(),
            model: "m".into(),
            ..Glance::default()
        }),
        status: None,
        runtime,
        catchup: Vec::new(),
    };
    let answered = |limits| {
        let mut page = online();
        page.act(json!({"type": "select", "session": SESSION}));
        // A wall the readings are counted from: a reset before it is past.
        page.act(json!({"type": "sight", "now_ms": 1.0, "wall_ms": 1_000_000}));

        page.down(&event(SESSION, headed(runtime(limits))))
    };
    let reading = |used: f64, reset_ms: Option<u64>| {
        Some(Limits {
            windows: vec![
                Window {
                    label: "5h".into(),
                    used,
                    reset_ms: reset_ms.map(Wall::from_millis),
                },
                Window {
                    label: "7d".into(),
                    used: 0.12,
                    reset_ms: None,
                },
            ],
        })
    };

    // No reading: no field, and the line is the one it was.
    let none = answered(None);

    assert!(none["state"].get("limits").is_none(), "{none}");
    assert_eq!(none["state"]["meta"], "dev · m · 6%");

    // A reading: the words a border says, in the palette's own word.
    let quiet = answered(reading(0.37, None));

    assert_eq!(quiet["state"]["limits"]["text"], "5h 37% · 7d 12%");
    assert_eq!(quiet["state"]["limits"]["level"], "muted");
    assert_eq!(quiet["state"]["meta"], "dev · m · 6% · 5h 37% · 7d 12%");

    let loud = answered(reading(0.96, None));

    assert_eq!(loud["state"]["limits"]["level"], "fault");
    let near = answered(reading(0.80, None));

    assert_eq!(near["state"]["limits"]["level"], "ask");

    // A window that reset is dropped, and a reading with nothing left is no
    // reading at all.
    let half = answered(reading(0.37, Some(999_000)));

    assert_eq!(half["state"]["limits"]["text"], "7d 12%");
    let stale = answered(Some(Limits {
        windows: vec![Window {
            label: "5h".into(),
            used: 0.37,
            reset_ms: Some(Wall::from_millis(999_000)),
        }],
    }));

    assert!(stale["state"].get("limits").is_none(), "{stale}");
    assert_eq!(stale["state"]["meta"], "dev · m · 6%");
}

#[test]
fn an_idle_page_looks_again_at_the_reset_and_the_window_is_gone() {
    use lh_client::protocol::Runtime;
    use lh_core::limits::{Limits, Window};

    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));
    // The page's own clock says where it stands: 1_000 ms since it loaded,
    // and a wall a reading is counted from.
    page.act(json!({"type": "sight", "now_ms": 1_000.0, "wall_ms": 1_000_000}));
    let head = Event::Head {
        next: 0,
        glance: Box::new(Glance {
            profile: "dev".into(),
            model: "m".into(),
            ..Glance::default()
        }),
        status: None,
        runtime: Runtime {
            context_used: Some(12_000),
            context_tokens: Some(200_000),
            // The window resets thirty seconds after the wall the page said.
            limits: Some(Limits {
                windows: vec![Window {
                    label: "5h".into(),
                    used: 0.37,
                    reset_ms: Some(Wall::from_millis(1_030_000)),
                }],
            }),
            ..Runtime::default()
        },
        catchup: Vec::new(),
    };
    let sight = |page: &mut Page, now_ms: f64, wall_ms: u64| {
        page.act(json!({"type": "sight", "now_ms": now_ms, "wall_ms": wall_ms}))
    };
    let headed = page.down(&event(SESSION, head));

    assert_eq!(headed["state"]["limits"]["text"], "5h 37%");
    // The instant the page is to look again, on its own clock: thirty
    // seconds after the one it sent.
    assert_eq!(headed["state"]["due"], 31_000);

    // Nothing of the owner's arrives: the page only looks again, and the
    // window it was told about has reset.
    let later = sight(&mut page, 31_000.0, 1_030_000);

    assert!(later["state"].get("limits").is_none(), "{later}");
    assert_eq!(later["state"]["meta"], "dev · m · 6%");

    // A reading whose windows name no reset has no instant to look again at.
    let quiet = sight(&mut page, 32_000.0, 1_031_000);

    assert!(quiet["state"].get("limits").is_none(), "{quiet}");
}

#[test]
fn an_idle_page_looks_again_when_the_cache_word_changes() {
    use lh_client::protocol::{CacheOutcome, Runtime};
    use lh_core::{model::CacheTtl, usage::Usage};

    let mut page = online();
    page.act(json!({"type": "select", "session": SESSION}));
    // The page's own clock, and a wall the cache is counted from.
    page.act(json!({"type": "sight", "now_ms": 1_000.0, "wall_ms": 100_000_000}));
    let head = Event::Head {
        next: 0,
        glance: Box::new(Glance {
            profile: "dev".into(),
            model: "m".into(),
            measured: Usage::from_anthropic(1, 0, None, None, None),
            // Counted seventeen minutes before the wall the page sent, of an
            // hour: forty-three are left of the countdown lh keeps.
            measured_ms: Wall::from_millis(100_000_000 - 17 * 60_000),
            cold_usd: Some(0.34),
            cache_ttl: Some(CacheTtl::OneHour),
            cache_outcome: Some(CacheOutcome::Unexplained),
            ..Glance::default()
        }),
        status: None,
        runtime: Runtime {
            context_used: Some(12_000),
            context_tokens: Some(200_000),
            ..Runtime::default()
        },
        catchup: Vec::new(),
    };
    let headed = page.down(&event(SESSION, head));

    // No plan is read here, and the page is still told when to look again: a
    // miss says why, and lh's countdown for it runs out at an instant nothing
    // of the owner's will announce.
    assert_eq!(headed["state"]["meta"], "dev · m · 6% · miss");
    assert_eq!(headed["state"]["due"], 1_000 + 43 * 60_000);

    // Nothing arrives: the page only looks again, and the word has turned.
    let later = page.act(
        json!({"type": "sight", "now_ms": (1_000 + 43 * 60_000) as f64,
        "wall_ms": 100_000_000 + 43 * 60_000}),
    );

    assert_eq!(later["state"]["meta"], "dev · m · 6% · stale $0.34");
    assert!(later["state"].get("due").is_none(), "{later}");

    // A countdown names its next minute, so the words keep step with the
    // clock it is counted on.
    page.act(json!({"type": "sight", "now_ms": 1_000.0, "wall_ms": 100_000_000}));
    let counted = page.down(&event(
        SESSION,
        Event::Head {
            next: 0,
            glance: Box::new(Glance {
                profile: "dev".into(),
                model: "m".into(),
                measured: Usage::from_anthropic(1, 0, None, None, None),
                measured_ms: Wall::from_millis(100_000_000 - 17 * 60_000),
                cold_usd: Some(0.34),
                cache_ttl: Some(CacheTtl::OneHour),
                cache_outcome: Some(CacheOutcome::Hit),
                ..Glance::default()
            }),
            status: None,
            runtime: Runtime {
                context_used: Some(12_000),
                context_tokens: Some(200_000),
                ..Runtime::default()
            },
            catchup: Vec::new(),
        },
    ));

    assert_eq!(counted["state"]["meta"], "dev · m · 6% · warm 43m");
    assert_eq!(counted["state"]["due"], 1_000 + 60_000);
}

#[test]
fn the_timeline_gives_up_its_oldest_rows_first() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    page.down(&record(0, started(1)));
    for at in 1..=300u64 {
        page.down(&record(at, told(&format!("prompt {at}"))));
    }

    let rows = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    let rows = rows.as_array().cloned().expect("rows to choose");
    let values: Vec<&str> = (rows.iter())
        .map(|row| row[1].as_str().expect("a value"))
        .collect();

    // The list has room for a bounded number of rows, and what goes is the
    // oldest of them: the row nearest where the conversation stands, and the
    // newest, are both still offered.
    assert_eq!(rows.len(), crate::coordinator::CHOICES_MOST);
    assert_eq!(values.last(), Some(&format!("{SESSION}:299").as_str()));
    assert_eq!(values[values.len() - 2], format!("{SESSION}:298"));
    assert!(
        rows.last().expect("a row")[0]
            .as_str()
            .expect("a label")
            .ends_with("prompt 300")
    );
    assert!(
        !values.contains(&format!("{SESSION}:0").as_str()),
        "the oldest row gave way"
    );
}

#[test]
fn the_way_back_is_named_for_the_newest_prompts_a_page_can_draw() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    page.down(&record(0, started(1)));
    for at in 1..=300u64 {
        page.down(&record(at, told(&format!("prompt {at}"))));
    }

    let answer = page.act(json!({"type": "sight", "now_ms": 1.0}));
    let listed = answer["state"]["rewindable"]
        .as_array()
        .cloned()
        .expect("the prompts a page draws a way back from");
    let ids: Vec<&str> = listed
        .iter()
        .map(|id| id.as_str().unwrap_or_default())
        .collect();

    // A page draws the newest blocks and no older one, so the state names the
    // prompts of those and gives up the oldest of them: a list longer than the
    // blocks beside it would be a list nothing draws.
    assert_eq!(ids.len(), crate::blocks::BLOCKS_MOST);
    assert_eq!(ids.first(), Some(&"45:user"));
    assert_eq!(ids.last(), Some(&"300:user"));
    assert!(!ids.contains(&"44:user"));
}

#[test]
fn the_timeline_keeps_the_rows_nearest_where_the_conversation_went_back_to() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    page.down(&record(0, started(1)));
    for at in 1..=200u64 {
        page.down(&record(at, told(&format!("a{at}"))));
    }
    // A longer branch written after it, and the conversation back inside the
    // first one.
    page.down(&record(
        201,
        record_of(json!({"type": "rewind", "to": 100})),
    ));
    for at in 202..=501u64 {
        page.down(&record(at, told(&format!("b{}", at - 201))));
    }
    page.down(&record(502, record_of(json!({"type": "rewind", "to": 50}))));

    let rows = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    let values: Vec<String> = rows
        .as_array()
        .expect("rows to choose")
        .iter()
        .map(|row| row[1].as_str().unwrap_or_default().to_owned())
        .collect();

    assert!(
        values.contains(&format!("{SESSION}:49")),
        "the row the conversation stands beside is offered"
    );
    assert!(
        values.contains(&format!("{SESSION}:501")),
        "and the newest of the branch written after it"
    );
    assert!(values.len() <= crate::coordinator::CHOICES_MOST);
}

#[test]
fn a_prompt_the_conversation_stands_on_is_no_way_back_and_a_later_one_is() {
    // Two prompts, and the conversation taken back to the state the first was
    // sent from: going there again changes nothing, and the branch the second
    // left is still a way back.
    let mut page = page([
        started(1),
        told("first"),
        said("one"),
        told("second"),
        said("two"),
        record_of(json!({"type": "rewind", "to": 1})),
    ]);

    let rows = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    let values: Vec<String> = rows
        .as_array()
        .cloned()
        .expect("rows to choose")
        .iter()
        .map(|row| row[1].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(!values.contains(&format!("{SESSION}:1")));
    assert!(values.contains(&format!("{SESSION}:3")));

    let answer = page.act(json!({"type": "sight", "now_ms": 1.0}));
    assert_eq!(answer["state"]["rewindable"], json!(["4:user"]));

    // A click that arrives on the prompt the conversation stands on says why
    // it does nothing.
    let refused = raw(
        &mut page,
        &format!(r#"{{"type":"rewind","session":"{SESSION}","block":"2:user"}}"#),
    );
    assert!(refused.get("ask").is_none());
    assert_eq!(notice_of(&refused), "already here");
}

#[test]
fn a_point_the_window_cannot_place_is_no_way_back() {
    // The window begins mid-log, and the state it begins in is one it holds no
    // record of: the prompt sent from it stands at a state the page cannot say
    // the leaving of.
    let mut page = page([]);
    let head = page.down(&head_of(SESSION, 13));
    let read = sent(&head, "read").pop().expect("a page of the log");
    let tag = read["tag"].as_u64().expect("a tag");
    page.down(&page_of(
        SESSION,
        tag,
        9,
        vec![
            started(2),
            told("first prompt"),
            said("one"),
            told("second prompt"),
        ],
    ));

    let rows = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    let values: Vec<String> = rows
        .as_array()
        .cloned()
        .expect("rows to choose")
        .iter()
        .map(|row| row[1].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        !values.contains(&format!("{SESSION}:9")),
        "the unplaced point is no row"
    );
    assert!(values.contains(&format!("{SESSION}:11")));

    let answer = page.act(json!({"type": "sight", "now_ms": 1.0}));
    assert_eq!(answer["state"]["rewindable"], json!(["12:user"]));

    let refused = raw(
        &mut page,
        &format!(r#"{{"type":"rewind","session":"{SESSION}","block":"10:user"}}"#),
    );
    assert!(refused.get("ask").is_none());
    assert_eq!(
        notice_of(&refused),
        "not rewound: that is no point of the session shown"
    );
}

#[test]
fn a_row_set_in_deeper_than_the_list_shows_stops_where_it_can_be_read() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);
    let mut seq = 0;
    for turn in 1..=6u64 {
        page.down(&record(seq, started(turn)));
        page.down(&record(seq + 1, told(&format!("prompt {turn}"))));
        page.down(&record(seq + 2, said("answer")));
        page.down(&record(seq + 3, done(turn)));
        seq += 4;
    }

    let rows = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    let labels: Vec<String> = rows
        .as_array()
        .cloned()
        .expect("rows to choose")
        .iter()
        .map(|row| row[0].as_str().unwrap_or_default().to_owned())
        .collect();
    let nest = |label: &str| (label.chars().take_while(|ch| *ch == '\u{a0}')).count() / 2;

    // Each prompt stands a row deeper than the one before it, until the nest
    // is as deep as a row of the list can show and be read at.
    assert_eq!(nest(&labels[0]), 0);
    assert_eq!(nest(&labels[3]), 3);
    assert_eq!(nest(&labels[4]), 4);
    assert_eq!(nest(&labels[5]), 4, "a row past the nest stops at it");
    assert!(labels[5].ends_with("prompt 6"));
}

#[test]
fn rows_that_differ_past_the_cut_are_told_apart_by_the_order_they_were_written_in() {
    let cut = "a".repeat(120);
    let mut page = page([
        started(1),
        told(&format!("{cut} one")),
        said("one"),
        told(&format!("{cut} two")),
        said("two"),
    ]);

    let rows = run(&mut page, "timeline", None)["ask"]["choices"].clone();
    let labels: Vec<String> = rows
        .as_array()
        .cloned()
        .expect("rows to choose")
        .iter()
        .map(|row| row[0].as_str().unwrap_or_default().to_owned())
        .collect();

    // The two prompts read as one row, and are told apart by their order all
    // the same: the ordinal is not the part the cut takes away.
    assert_eq!(labels.len(), 2);
    assert!(labels[0].ends_with("(1 of 2)"), "{:?}", labels[0]);
    assert!(labels[1].ends_with("(2 of 2)"), "{:?}", labels[1]);
}

#[test]
fn a_jump_the_stream_took_away_is_no_longer_waited_on() {
    let mut page = page([started(1), told("first prompt"), said("an answer"), done(1)]);
    let answer = run(&mut page, "timeline", Some(&format!("{SESSION}:1")));
    assert_eq!(sent(&answer, "rewind").len(), 1);

    // The stream goes before the owner writes the jump down: nothing here can
    // settle it, and it is no jump this page waits on.
    page.act(json!({"type": "lost"}));
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    page.down(&briefs(vec![brief(SESSION)]));
    page.act(json!({"type": "select", "session": SESSION}));
    page.down(&head_of(SESSION, 5));

    // The log says the jump landed all the same: the prompt is not this page's
    // to put in the draft twice.
    let back = page.down(&record(5, record_of(json!({"type": "rewind", "to": 1}))));
    assert_eq!(back["returned"], Value::Null);
    assert!(back.get("insert").is_none());
}

#[test]
fn a_notice_says_whether_something_happened_or_did_not() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);

    // A command there is none of: the person's word went nowhere, and it says
    // so in the fault.
    let refused = run(&mut page, "no such command", None);
    assert_eq!(notice_of(&refused), "there is no command no such command");
    assert_eq!(severity_of(&refused), "problem");

    // A warmth the owner answered: it happened, and it reads as it always did.
    let tag = sent(&run(&mut page, "warm", None), "warm")[0]["tag"]
        .as_u64()
        .expect("a tag");
    let warmed = page.down(&Down::Done { tag });
    assert_eq!(notice_of(&warmed), "cache warmed");
    assert_eq!(severity_of(&warmed), "info");

    // The same words twice are two sayings: the page starts the notice it is
    // showing again, and the time it stands is the state's to name.
    let first = run(&mut page, "no such command", None);
    let again = run(&mut page, "no such command", None);

    assert_eq!(notice_of(&first), notice_of(&again));
    assert_ne!(
        first["state"]["notice"]["id"], again["state"]["notice"]["id"],
        "the second saying is another one"
    );
    assert_eq!(again["state"]["notice"]["in_ms"], 3_000);
}

#[test]
fn the_notices_said_are_kept_twenty_deep() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);

    let mut said = Value::Null;
    for at in 0..25 {
        said = run(&mut page, &format!("no such {at}"), None);
    }

    let kept = said["state"]["notices"].as_array().expect("the log");
    assert_eq!(kept.len(), 20, "twenty are kept");
    assert_eq!(
        kept[0]["text"], "there is no command no such 5",
        "the oldest gave way"
    );
    assert_eq!(
        kept[19]["text"], "there is no command no such 24",
        "the newest is last"
    );
    assert_eq!(kept[0]["severity"], "problem");
    assert!(
        kept[0].get("in_ms").is_none(),
        "a row of the log stands for no time of its own"
    );

    // A person's action puts the word away, and the log is not said again
    // while it says the same.
    let quiet = page.act(json!({"type": "select", "session": SESSION}));
    assert_eq!(quiet["state"]["notice"], Value::Null);
    assert!(quiet["state"].get("notices").is_none());
}

#[test]
fn a_notice_never_grows_the_answer_past_its_bound() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);

    let long = "z".repeat(200);
    let mut said = Value::Null;
    for at in 0..21 {
        said = run(&mut page, &format!("{long}{at}"), None);
    }

    let kept = said["state"]["notices"].as_array().expect("the log");
    assert_eq!(kept.len(), 20, "what is kept is bounded, not what is said");
    assert!(
        serde_json::to_string(&said).expect("JSON").len() <= crate::abi::ANSWER_MOST,
        "the log is small enough to go in every answer"
    );
}

#[test]
fn a_row_of_the_log_says_when_it_was_said() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);

    // A sight is when the page says what its clock reads, on the wall as on
    // its own: the minute and second of a notice are read through it.
    page.act(json!({"type": "sight", "now_ms": 1_000.0, "wall_ms": 1_000_000}));

    let said = run(&mut page, "no such", None);

    assert_eq!(said["state"]["notice"]["at"], "00:16:40");

    let kept = said["state"]["notices"].as_array().expect("the log");

    assert_eq!(
        kept[kept.len() - 1]["at"],
        "00:16:40",
        "the same second, as the log keeps it"
    );
}

#[test]
fn a_word_standing_is_the_one_the_owner_s_lines_leave_standing() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);

    let said = run(&mut page, "no such", None);
    let id = said["state"]["notice"]["id"].clone();
    let in_ms = said["state"]["notice"]["in_ms"].clone();

    // Nothing of the owner's is the person's doing: the word standing is the
    // one already standing, with the time it was given and not another.
    let later = page.down(&briefs(vec![brief(SESSION)]));

    assert_eq!(notice_of(&later), "there is no command no such");
    assert_eq!(later["state"]["notice"]["id"], id);
    assert_eq!(later["state"]["notice"]["in_ms"], in_ms);
}

#[test]
fn a_name_a_page_gives_is_not_an_answer_no_page_can_be_told() {
    let mut page = Page::new();
    reach_head(&mut page, Glance::default(), None);

    let long = "z".repeat(4_000);
    let said = run(&mut page, &long, None);
    let kept = said["state"]["notices"].as_array().expect("the log");
    let row = kept[kept.len() - 1]["text"].as_str().expect("words");

    assert_eq!(
        row.chars().count(),
        200,
        "the terminal's bound on a row of its own"
    );
    assert!(row.ends_with('…'), "and it says where it was cut: {row}");
    assert_eq!(notice_of(&said).chars().count(), 200);

    // Twenty of them is a log a page can still be told whole.
    let mut last = Value::Null;
    for at in 0..20 {
        last = run(&mut page, &format!("{long}{at}"), None);
    }

    assert!(
        serde_json::to_string(&last).expect("JSON").len() <= crate::abi::ANSWER_MOST,
        "the log of the longest words there can be still fits one answer"
    );
}

#[test]
fn a_put_away_session_rings_only_inside_the_selected_tree() {
    let mut page = Page::new();
    page.act(json!({"type": "connect", "client": CLIENT}));
    page.down(&hello());
    let with = |id: &str, phase: Phase, archived: bool| Brief {
        phase: Some(phase),
        archived,
        ..brief(id)
    };
    page.down(&briefs(vec![
        with("s1", Phase::Tool, false),
        with("other/x", Phase::Tool, true),
        with("s1/child", Phase::Tool, true),
    ]));
    page.act(json!({"type": "select", "session": "s1"}));

    // A put-away session outside the selected tree stays silent.
    page.down(&briefs(vec![with("other/x", Phase::Approval, true)]));
    assert_eq!(rung(&mut page, 0, true, "all"), Value::Null);

    // One inside the selected session's tree rings.
    page.down(&briefs(vec![with("s1/child", Phase::Approval, true)]));
    assert_eq!(rung(&mut page, 10_000, true, "all")["title"], "child");
}
