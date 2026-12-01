//! Streaming cold reports share the owner's framing, and keep answers at Done.
use lh_core::{
    conversation::{Message, Role},
    error::Error,
    record::InputOrigin,
};
use lh_daemon::{
    actor::Report,
    log::{self, Log, RECORD_LIMIT},
};
use lh_session::{
    fold::State,
    machine::{Effect, Input, Machine},
    record::{Edit, EditKind, Entry, Record, VERSION},
};
use std::{fs, io::Write};

use super::common::*;

/// Builds a valid finished turn through the actual portable machine.
fn records() -> Vec<Record> {
    let mut records = opening();
    let (mut machine, first) = Machine::new(config(), State::replay(&records).unwrap()).unwrap();
    for effect in first {
        if let Effect::Append(record) = effect {
            records.push(*record);
        }
    }
    let inputs = [
        Input::Prompt {
            own: None,
            attended: false,
            grant: None,
            client: CLIENT.into(),
            key: 1,
            text: "hello".into(),
            files: Vec::new(),
            origin: InputOrigin::View,
        },
        Input::Replied {
            request: 1,
            exchange: Box::new(answer("original answer")),
        },
    ];
    for input in inputs {
        for effect in machine.handle(input, now(1)) {
            if let Effect::Append(record) = effect {
                records.push(*record);
            }
        }
    }
    records
}

/// Writes exactly the supplied records, without hiding a format validation error.
fn write(dir: &Dir, records: &[Record]) {
    let mut log = Log::create(&dir.0).unwrap();
    for record in records {
        log.append(record).unwrap();
    }
    log.sync().unwrap();
}

/// Readers ignore a torn final record without modifying it; the owner still cuts it on open.
#[test]
fn torn_last_line_is_ignored_by_streaming_report_and_trimmed_only_by_owner() {
    let dir = Dir::new();
    let records = records();
    write(&dir, &records);
    let whole = fs::read(dir.log()).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(dir.log())
        .unwrap()
        .write_all(b"{\"type\":")
        .unwrap();
    let torn = fs::read(dir.log()).unwrap();
    let report = Report::read(&dir.0).unwrap();
    assert_eq!(report.answer.as_deref(), Some("original answer"));
    // A window is the running config's, and a log holds none.
    assert_eq!(report.context_tokens, None);
    assert_eq!(
        report.ended.unwrap().said.as_deref(),
        Some("original answer")
    );
    assert_eq!(log::read(&dir.0).unwrap().len(), records.len());
    assert_eq!(fs::read(dir.log()).unwrap(), torn);
    assert_eq!(Log::open(&dir.0).unwrap().1.len(), records.len());
    assert_eq!(fs::read(dir.log()).unwrap(), whole);
}

/// Unknown versions remain unreadable to the report fold, not silently converted or skipped.
#[test]
fn streaming_report_rejects_unknown_version() {
    let dir = Dir::new();
    let mut records = opening();
    let Record::Session(header) = &mut records[0] else {
        panic!()
    };
    header.version = VERSION + 1;
    write(&dir, &records);
    assert_eq!(Report::read(&dir.0).unwrap_err().name(), "InvalidRecord");
    assert_eq!(log::read(&dir.0).unwrap().len(), records.len());
}

/// An idle edit changes context, not the answer the preceding turn actually returned.
#[test]
fn report_keeps_answer_at_done_before_a_later_context_edit() {
    let dir = Dir::new();
    let mut records = records();
    records.push(Record::Edit(Edit {
        kind: EditKind::Manual,
        frame: None,
        entries: vec![Entry::New(Box::new(Message::text(
            Role::Assistant,
            "rewritten".into(),
        )))],
    }));
    State::replay(&records).unwrap();
    write(&dir, &records);
    assert_eq!(
        Report::read(&dir.0).unwrap().answer.as_deref(),
        Some("original answer")
    );
}

/// The shared parser bounds a line and propagates a visitor failure without scanning further.
#[test]
fn streaming_parser_enforces_line_limit_and_visitor_errors() {
    let dir = Dir::new();
    write(&dir, &opening());
    let mut visited = 0;
    let error = log::scan(&dir.0, |seq, _| {
        assert_eq!(seq, 0);
        visited += 1;
        Err(Error::new("StopScan"))
    })
    .unwrap_err();
    assert_eq!(error.name(), "StopScan");
    assert_eq!(visited, 1);
    fs::OpenOptions::new()
        .append(true)
        .open(dir.log())
        .unwrap()
        .write_all(&vec![b'x'; RECORD_LIMIT + 1])
        .unwrap();
    assert_eq!(Report::read(&dir.0).unwrap_err().name(), "RecordLimit");
    assert_eq!(Log::open(&dir.0).err().unwrap().name(), "RecordLimit");
}

/// `.brief` skips full log replay when `(shape, VERSION, log_len, log_mtime, seen_mtime)`
/// matches, and invalidates cleanly on `.seen` change, `VERSION` bump, an older
/// shape, or corruption.
#[test]
fn brief_cache_skips_log_replay_and_invalidates_on_seen_version_or_corruption() {
    let dir = Dir::new();
    let records = records();
    write(&dir, &records);

    let first = Report::read(&dir.0).unwrap();
    assert_eq!(first.answer.as_deref(), Some("original answer"));
    let brief_path = dir.0.path().join(lh_daemon::actor::BRIEF);
    assert!(brief_path.exists());

    // Prove a cache hit skips `log::scan`: replace `log.jsonl` with invalid
    // bytes of the exact same length and restore its exact original mtime.
    let original_bytes = fs::read(dir.log()).unwrap();
    let original_modified = fs::metadata(dir.log()).unwrap().modified().unwrap();
    let mut bogus = vec![b'!'; original_bytes.len()];
    *bogus.last_mut().unwrap() = b'\n';
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(dir.log())
            .unwrap();
        file.write_all(&bogus).unwrap();
        file.set_modified(original_modified).unwrap();
    }

    let cached = Report::read(&dir.0).unwrap();
    assert_eq!(cached.answer.as_deref(), Some("original answer"));
    assert_eq!(cached.glance, first.glance);
    assert_eq!(cached.glance.opening.as_deref(), Some("hello"));

    // Creating `.seen` changes `seen_mtime`, invalidating `.brief` so `log::scan`
    // runs (and sees the bogus log until we restore the valid log).
    lh_host::file::replace(&dir.0, lh_daemon::registry::SEEN, b"1").unwrap();
    assert!(Report::read(&dir.0).is_err());

    // Restore the valid log and verify `.brief` refreshes cleanly.
    fs::write(dir.log(), &original_bytes).unwrap();
    let refreshed = Report::read(&dir.0).unwrap();
    assert_eq!(refreshed.answer.as_deref(), Some("original answer"));

    // A VERSION mismatch in `.brief` invalidates the cache and falls back to `log::scan`.
    let mut json: serde_json::Value =
        serde_json::from_slice(&fs::read(&brief_path).unwrap()).unwrap();
    json["version"] = serde_json::json!(VERSION + 1);
    json["answer"] = serde_json::json!("stale answer");
    lh_host::file::replace_with(
        &dir.0,
        lh_daemon::actor::BRIEF,
        &[&serde_json::to_vec(&json).unwrap(), b"\n"],
    )
    .unwrap();
    let after_version = Report::read(&dir.0).unwrap();
    assert_eq!(after_version.answer.as_deref(), Some("original answer"));

    // A cache written before `.brief` said its shape holds less than one
    // now does, and is replayed rather than taken.
    let mut json: serde_json::Value =
        serde_json::from_slice(&fs::read(&brief_path).unwrap()).unwrap();
    json.as_object_mut().unwrap().remove("shape");
    json["answer"] = serde_json::json!("stale answer");
    lh_host::file::replace_with(
        &dir.0,
        lh_daemon::actor::BRIEF,
        &[&serde_json::to_vec(&json).unwrap(), b"\n"],
    )
    .unwrap();
    let after_shape = Report::read(&dir.0).unwrap();
    assert_eq!(after_shape.answer.as_deref(), Some("original answer"));

    // Corrupt `.brief` falls back to `log::scan` and repairs `.brief`.
    lh_host::file::replace_with(&dir.0, lh_daemon::actor::BRIEF, &[b"{not json"]).unwrap();
    let after_corrupt = Report::read(&dir.0).unwrap();
    assert_eq!(after_corrupt.answer.as_deref(), Some("original answer"));
    let repaired: serde_json::Value =
        serde_json::from_slice(&fs::read(&brief_path).unwrap()).unwrap();
    assert_eq!(repaired["version"], serde_json::json!(VERSION));
}

/// A hard-linked `log.jsonl` (`nlink > 1`) is rejected with `UnsafePermissions`
/// even when a matching `.brief` cache already exists.
#[test]
fn brief_cache_never_bypasses_hard_link_check_on_log() {
    let dir = Dir::new();
    write(&dir, &records());

    // Populate `.brief` first.
    let report = Report::read(&dir.0).unwrap();
    assert_eq!(report.answer.as_deref(), Some("original answer"));
    assert!(dir.0.path().join(lh_daemon::actor::BRIEF).exists());

    // Hard-link `log.jsonl` so `nlink == 2`.
    let link = dir.0.path().join("log.link");
    fs::hard_link(dir.log(), &link).unwrap();

    let error = Report::read(&dir.0).unwrap_err();
    assert_eq!(error.name(), "UnsafePermissions");
}
