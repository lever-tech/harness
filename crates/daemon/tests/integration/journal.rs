//! What people asked to be done is kept as it came, and the prompts they
//! wrote are recalled from it.
use super::common::*;
use lh_daemon::{
    connection::{Connection, House},
    journal::Journal,
};
use lh_host::{clock::Clock, file::Open};
use lh_session::protocol::{Down, Recalled, VERSION};
use serde_json::{Value, json};
use std::{
    io::Write,
    sync::mpsc::{Receiver, channel},
};

/// A connection to an owner that keeps its journal in `dir`, greeted.
fn connected(dir: &Dir) -> (Connection, Receiver<Down>, impl Sized) {
    let (registry, posts) = channel();
    let (send, down) = channel();
    let journal = Journal::open(&dir.0, Clock::test(None));
    let house = House::new(String::new(), journal);
    let mut connection = Connection::new(registry, house, send.into());

    let hello = json!({"type": "hello", "version": VERSION, "client": CLIENT});
    connection.read(hello.to_string().as_bytes());
    assert!(matches!(down.try_recv(), Ok(Down::Hello { .. })));

    (connection, down, posts)
}

fn prompt(key: u64, text: &str) -> Value {
    json!({"type": "prompt", "tag": key, "session": "abcd1234", "key": key, "text": text})
}

/// The words of what was recalled, and nothing of how each came to be.
fn texts(prompts: Vec<Recalled>) -> Vec<String> {
    prompts.into_iter().map(|prompt| prompt.text).collect()
}

fn recalled(connection: &mut Connection, down: &Receiver<Down>) -> Vec<Recalled> {
    connection.read(br#"{"type":"recall","tag":1}"#);

    match down.try_iter().last() {
        Some(Down::Recall { prompts, .. }) => prompts,
        _ => panic!("recall"),
    }
}

#[test]
fn what_was_asked_is_kept_as_it_came_and_the_prompts_come_back() {
    let dir = Dir::new();
    let (mut connection, down, _posts) = connected(&dir);

    let came = [
        prompt(1, "fix the login"),
        json!({"type": "watch"}),
        prompt(2, "go on"),
        json!({"type": "stop", "session": "abcd1234"}),
        prompt(3, "fix the login"),
        json!({"type": "read", "tag": 1, "session": "abcd1234", "before": 1, "limit": 1}),
        json!({"type": "did", "session": "abcd1234", "what": "zoom"}),
    ];
    for line in &came {
        connection.read(line.to_string().as_bytes());
    }

    // The newest first, each once.
    assert_eq!(
        texts(recalled(&mut connection, &down)),
        ["fix the login", "go on"]
    );

    // What only looks is not kept. The rest is, with when and from whom.
    let kept = std::fs::read_to_string(dir.0.path().join("journal.jsonl")).unwrap();
    let kept: Vec<Value> = (kept.lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let ups: Vec<&Value> = kept.iter().map(|entry| &entry["up"]).collect();

    // So is what the person did in the client that asked for nothing.
    assert_eq!(ups, [&came[0], &came[2], &came[3], &came[4], &came[6]]);
    assert_eq!(kept[0]["client"], CLIENT);
    assert!(kept[0]["at"].as_u64().unwrap() > 0);

    // Another start of the owner recalls the same.
    let (mut connection, down, _posts) = connected(&dir);
    assert_eq!(
        texts(recalled(&mut connection, &down)),
        ["fix the login", "go on"]
    );
}

#[test]
fn what_a_client_is_told_could_not_be_done_is_kept_beside_what_it_asked() {
    let dir = Dir::new();
    let (mut connection, down, _posts) = connected(&dir);

    // Words no line could be run with are refused before any session is asked.
    let shell = json!({"name": "shell", "words": ["a\u{0}b"]});
    let set = json!({"type": "set", "tag": 7, "session": "abcd1234", "shell": shell});
    connection.read(set.to_string().as_bytes());

    let told = serde_json::to_value(down.try_recv().unwrap()).unwrap();
    assert_eq!(told["type"], "failed");

    let kept = std::fs::read_to_string(dir.0.path().join("journal.jsonl")).unwrap();
    let kept: Vec<Value> = (kept.lines())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();

    // What was asked, then what came of it; the greeting is no refusal.
    assert_eq!(kept.len(), 2);
    assert_eq!(kept[0]["up"], set);
    assert_eq!(kept[1]["down"], told);
    assert_eq!(kept[1]["client"], CLIENT);

    // A line that is no prompt is not recalled as one.
    assert!(recalled(&mut connection, &down).is_empty());
}

#[test]
fn a_line_that_is_no_message_now_is_passed_over() {
    let dir = Dir::new();
    let old = concat!(
        r#"{"at":1,"client":"00000000000000aa","up":{"type":"prompt","words":"of another version"}}"#,
        "\n",
        "not a line of it at all\n",
        r#"{"at":2,"client":"00000000000000aa","up":{"type":"prompt","tag":1,"session":"s","key":1,"text":"kept"}}"#,
        "\n",
    );
    let mut file = dir.0.file("journal.jsonl", Open::Either).unwrap();
    file.write_all(old.as_bytes()).unwrap();

    let (mut connection, down, _posts) = connected(&dir);
    assert_eq!(texts(recalled(&mut connection, &down)), ["kept"]);
}

#[test]
fn an_owner_that_keeps_none_recalls_none() {
    let (registry, _posts) = channel();
    let (send, down) = channel();
    let house = House::new(String::new(), Journal::default());
    let mut connection = Connection::new(registry, house, send.into());

    let hello = json!({"type": "hello", "version": VERSION, "client": CLIENT});
    connection.read(hello.to_string().as_bytes());

    assert!(recalled(&mut connection, &down).is_empty());
}

/// What a person cleared from a draft, or put away with its session, is kept
/// like a prompt written and never sent: recall lists it, and says so.
#[test]
fn what_was_never_sent_is_recalled_as_one_nobody_sent() {
    let dir = Dir::new();
    let (mut connection, down, _posts) = connected(&dir);

    connection.read(prompt(1, "sent once").to_string().as_bytes());
    let dropped = json!({
        "type": "unsent",
        "session": "abcd1234",
        "text": "half a thought\nand the rest of it",
    });
    connection.read(dropped.to_string().as_bytes());

    // The newest first, and the two are told apart.
    let prompts = recalled(&mut connection, &down);
    assert_eq!(
        texts(prompts.clone()),
        ["half a thought\nand the rest of it", "sent once"]
    );
    assert!(prompts[0].unsent && !prompts[1].unsent, "{prompts:?}");

    // It is the journal's, as a prompt is: another start of the owner recalls
    // the same, and nothing of it needed a session.
    let kept = std::fs::read_to_string(dir.0.path().join("journal.jsonl")).unwrap();
    let kept: Vec<Value> = kept
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(kept[1]["up"], dropped);

    let (mut connection, down, _posts) = connected(&dir);
    let again = recalled(&mut connection, &down);
    assert_eq!(texts(again.clone()), texts(prompts));
    assert!(again[0].unsent);
}
