//! Explicit fake-owner input, not a cache in Core. Literal rows are the oracle.
use super::*;
use lh_core::{
    conversation::{Call as ToolCall, Status, ToolResult},
    projection::{self, Source},
};

pub(crate) fn refill(core: &mut Core, records: &[Record]) {
    let Some(query) = core.detail_query().cloned() else {
        return;
    };
    let mut replay = core.detail_begin(query.clone()).unwrap();
    while let Some(projection::Read::Record {
        revision,
        index,
        offset,
    }) = replay.need()
    {
        let record = lh_core::wire::Recorded::from_record(&records[index as usize]).unwrap();
        let part = projection::fragment(&record, revision, index, Source::default(), offset);
        let reply = projection::Reply::Fragment(part.unwrap());
        replay.give(reply, Moment::default()).unwrap();
    }
    core.detail_end(replay).unwrap();
}
fn texts(core: &Core) -> Vec<String> {
    core.body.iter().map(Row::text).collect()
}
/// Clicks the first fold header.
fn toggle(core: &mut Core) {
    core.row_click(*core.folds.keys().next().unwrap());
}
fn records(command: &str) -> Vec<Record> {
    let mut call = Message::text(Role::Assistant, String::new());
    let arguments = serde_json::json!({"command":command}).to_string();
    call.tool_calls.push(ToolCall::shell("a".into(), arguments));
    let result = ToolResult {
        exit_code: Some(0),
        ..ToolResult::new(Status::Exited)
    };
    [
        Message::text(Role::User, "go".into()),
        call,
        Message::tool("a".into(), result, "not rendered".into()),
        Message::text(Role::Assistant, "answer".into()),
    ]
    .into_iter()
    .map(|message| Record::Message {
        input: None,
        message,
    })
    .collect()
}
fn seeded(records: &[Record], window: usize) -> Core {
    let mut core = Core::new(Meta::default(), window);
    let head = lh_core::Head {
        records: records.len() as u64,
        total_records: records.len() as u64,
        revision: [7, 9],
        ..Default::default()
    };
    core.seed_begin(&mut Local::default(), &head, &Program::default());
    for (index, record) in records.iter().enumerate() {
        let (index, source) = (index as u64, Source::default());
        core.seed_display(
            lh_core::wire::Recorded::from_record(record).unwrap(),
            &head,
            index,
            source,
            Moment::default(),
        );
    }
    core.seed_end(&head, None);
    core
}
#[test]
fn closed_details_keep_only_sources_and_completed_refills_restore_literal_rows() {
    let records = records("printf hello");
    let mut core = seeded(&records, WINDOW_BYTES);
    let closed = ["go", "", "▸ 1 call · printf hello", "", "answer"];
    assert_eq!(texts(&core), closed);
    assert_eq!(core.groups.len(), 1);
    toggle(&mut core);
    let query = core.detail_query().unwrap();
    assert_eq!(
        (query.first, query.records),
        (0, 3),
        "call definition and semantic context belong to refill"
    );
    assert!(
        !core.body.iter().any(|row| row.text().starts_with("$")),
        "descriptor is not completed materialization"
    );
    refill(&mut core, &records);
    let opened = [
        "go",
        "",
        "▾ 1 call · printf hello",
        "$ printf hello",
        "",
        "answer",
    ];
    assert_eq!(texts(&core), opened);
    assert_eq!(
        core.body_bytes,
        core.body.iter().map(Row::bytes).sum::<usize>()
    );
    toggle(&mut core);
    refill(&mut core, &records);
    assert_eq!(texts(&core), closed);
}
#[test]
fn stale_click_edit_and_fragment_do_not_adopt_or_consume_newer_details() {
    let records = records("echo é");
    let mut core = seeded(&records, WINDOW_BYTES);
    let header = *core.folds.keys().next().unwrap();
    core.row_click(header);
    let old = core.detail_query().unwrap().clone();
    let old_replay = core.detail_begin(old.clone()).unwrap();
    core.row_click(header);
    let current = core.detail_query().unwrap().clone();
    assert_ne!(current, old);
    assert!(core.detail_end(old_replay).is_err());
    assert_eq!(core.detail_query(), Some(&current));
    let mut replay = core.detail_begin(current.clone()).unwrap();
    let value = lh_core::wire::Recorded::from_record(&records[0]).unwrap();
    let mut part = projection::fragment(&value, current.revision, 0, Source::default(), 0).unwrap();
    part.revision[1] -= 1;
    let given = replay.give(projection::Reply::Fragment(part), Moment::default());
    assert!(given.is_err());
    let need = replay.need();
    assert!(matches!(
        need,
        Some(projection::Read::Record {
            index: 0,
            offset: 0,
            ..
        })
    ));
    core.display.as_mut().unwrap().0[1] += 1;
    assert!(core.detail_end(replay).is_err());
    assert_eq!(core.detail_query(), Some(&current));
}
#[test]
fn fragmented_command_details_use_the_same_window_without_retained_copies() {
    let records = records(&"é".repeat(20_000));
    let mut core = seeded(&records, 128 * 1024);
    toggle(&mut core);
    refill(&mut core, &records);
    assert!(texts(&core).iter().any(|row| row.starts_with("▾ 1 call")));
    assert!(core.body_bytes <= core.budget());
    assert!(core.body_metadata <= WINDOW_METADATA);
    assert!(core.body.len() <= WINDOW_ROWS);
    assert!(core.groups.values().all(|details| details.through == 3));
    // Metadata contains only source coordinates. Its size does not grow with
    // either the 40 KiB command or its expanded string allocation.
    assert!(std::mem::size_of::<Details>() < 128);
}
