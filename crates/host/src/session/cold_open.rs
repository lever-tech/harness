//! M34's explicit release-only measurement, not a wall-time gate. The fixture
//! is streamed as literal current-format records, independent of Journal and
//! History. All of its dense conversation remains active; no edits, sparse
//! allocation, provider, checkpoint, or second fold makes the open cheaper.
use super::{LOG, Session, physical::measured::Observer};
use crate::{cancel, clock::Clock, file};
use lh_core::{conversation::Role, record::Outcome};
use serde_json::{Value, json};
use std::{
    io::{BufWriter, Write},
    path::Path,
};

const GIB: u64 = 1 << 30;
const FIRST: &str = "cold-open-first-prompt";
const LAST: &str = "cold-open-last-prompt";
const TAIL: &str = "cold-open-tail-sentinel:";
const ROW: &str = "synthetic cold-open conversation\n";
const REPEATS: usize = 128 * 1024 / ROW.len();

fn line(value: Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    bytes
}

fn turn(prompt: &str, answer: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for value in [
        json!({"type":"started", "at_ms":0}),
        json!({"type":"message", "message":{"role":"user", "content":prompt}}),
        json!({"type":"message", "message":{"role":"assistant", "content":answer}}),
        json!({"type":"done", "outcome":"completed", "error":null, "total_ms":0,"ended_unix_ms":0,"by_phase":{"queued":0}}),
    ] {
        bytes.extend(line(value));
    }
    bytes
}

/// Returns independently known turn and final-padding counts. Only a bounded
/// record/batch is ever buffered, not a GiB JSON value or a generated History.
fn generate(path: &Path) -> (usize, usize) {
    let directory = file::Directory::create(path).unwrap();
    let mut log = BufWriter::new(directory.file(LOG, file::Open::New).unwrap());
    let mut prefix = Vec::new();
    for value in [
        json!({"type":"session", "version":crate::session::VERSION,
            "shell":["/bin/sh", "-c"], "created_ms":0}),
        json!({"type":"frame", "endpoint":"http://127.0.0.1:1/model",
            "wire":"chat_completions", "model":"fixture", "instructions":"fixture",
            "effort":null, "max_tokens":null, "tools":[], "extra_body":null, "cache_ttl":null}),
        json!({"type":"settings", "name":null, "profile":"fixture",
            "effort":null, "shell":null}),
    ] {
        prefix.extend(line(value));
    }
    let regular = turn(FIRST, &ROW.repeat(REPEATS));
    let last = turn(LAST, TAIL);
    let available = GIB - prefix.len() as u64 - last.len() as u64;
    let regular_turns = usize::try_from(available / regular.len() as u64).unwrap();
    let padding = usize::try_from(available % regular.len() as u64).unwrap();
    let last = turn(LAST, &format!("{TAIL}{}", "x".repeat(padding)));
    // Stronger than the per-line bound: even an entire turn fits. The final
    // ASCII padding is message content, so it adds exactly one byte per byte.
    assert!(regular.len() < super::RECORD_LIMIT && last.len() < super::RECORD_LIMIT);
    log.write_all(&prefix).unwrap();
    for _ in 0..regular_turns {
        log.write_all(&regular).unwrap();
    }
    log.write_all(&last).unwrap();
    let log = log.into_inner().unwrap();
    log.sync_all().unwrap();
    directory.sync().unwrap();
    assert_eq!(log.metadata().unwrap().len(), GIB);
    (regular_turns + 1, padding)
}

#[test]
#[ignore = "generated 1 GiB cold-owner measurement; only mk test-release selects it"]
fn generated_gib_cold_open() {
    let root = lh_testkit::tempdir();
    let path = root.path().join("cold-open");
    let (turns, padding) = generate(&path);
    // Cold OWNER, not a claim that the OS page cache was purged. The fixture's
    // generation and sync, and the independent assertions, are not timed.
    let observed = Observer::new(&path);
    let clock = Clock::default();
    let flag = cancel::Flag::new(false);
    let start = clock.now();
    let mut session = Session::existing(&path).unwrap();
    session.load(&flag).unwrap();
    let elapsed = clock.since(start);
    let counts = observed.counts();
    println!(
        "measurement: cold-owner open; fixture {GIB} bytes; {:.3} s; physical validation {} bytes, views {} bytes, {} reads; no cold-open budget; generation/sync excluded; OS cache not purged",
        elapsed.as_secs_f64(),
        counts.validation,
        counts.views(),
        counts.reads,
    );
    assert_eq!(counts.validation, GIB, "every physical log byte read once");
    assert_eq!(counts.views(), 0, "no second reader/fold during cold open");
    assert!(counts.reads > 0);
    assert_eq!(session.bytes(), GIB);
    assert_eq!(session.journal.projection_end().unwrap(), GIB);
    let history = &session.history;
    assert!(history.header().is_some());
    assert_eq!(history.completed, Some(GIB));
    assert!(!history.torn && !history.open && !history.keep);
    assert_eq!(history.ended, Some(Ok(Outcome::Completed)));
    assert_eq!(history.turns, turns as u64);
    assert_eq!(history.messages.len(), 1 + 2 * turns);
    assert_eq!(history.prompts.len(), turns);
    assert_eq!(history.messages[0].role, Role::System);
    assert_eq!(history.messages[0].content.as_deref(), Some("fixture"));
    assert_eq!(history.frame.as_ref().unwrap().model, "fixture");
    assert_eq!(history.settings.as_ref().unwrap().profile, "fixture");
    let dense = ROW.repeat(REPEATS);
    for (index, pair) in history.messages[1..].as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(history.prompts[index], 1 + 2 * index);
        assert_eq!(pair[0].role, Role::User);
        assert_eq!(pair[1].role, Role::Assistant);
        if index + 1 == turns {
            assert_eq!(pair[0].content.as_deref(), Some(LAST));
            let answer = pair[1].content.as_deref().unwrap();
            assert!(answer.starts_with(TAIL));
            assert_eq!(answer.len(), TAIL.len() + padding);
            assert!(
                answer.as_bytes()[TAIL.len()..]
                    .iter()
                    .all(|byte| *byte == b'x')
            );
        } else {
            assert_eq!(pair[0].content.as_deref(), Some(FIRST));
            assert_eq!(pair[1].content.as_deref(), Some(dense.as_str()));
        }
    }
    // An unchanged retained fold must not validate or replay the GiB again.
    session.release();
    assert!(session.acquire(&flag).unwrap());
    assert_eq!(observed.counts(), counts);
    assert_eq!(session.bytes(), GIB);
}
