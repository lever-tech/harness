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
