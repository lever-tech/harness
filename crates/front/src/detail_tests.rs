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
    let closed = ["go", "", " ▸ 1 call", "", "answer"];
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
    let opened = ["go", "", " ▾ 1 call", " └ $ printf hello", "", "answer"];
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
    assert!(texts(&core).iter().any(|row| row.starts_with(" ▾ 1 call")));
    assert!(core.body_bytes <= core.budget());
    assert!(core.body_metadata <= WINDOW_METADATA);
    assert!(core.body.len() <= WINDOW_ROWS);
    assert!(core.groups.values().all(|details| details.through == 3));
    // Metadata holds only source coordinates; its size ignores both the 40 KiB
    // command and its expanded string allocation.
    assert!(std::mem::size_of::<Details>() < 128);
}

fn calls(count: usize) -> Vec<Record> {
    let mut message = Message::text(Role::Assistant, String::new());
    for index in 0..count {
        let arguments = serde_json::json!({"command": format!("echo {index}")}).to_string();
        message
            .tool_calls
            .push(ToolCall::shell(format!("c{index}"), arguments));
    }
    let results = (0..count).map(|index| Record::Message {
        input: None,
        message: Message::tool(
            format!("c{index}"),
            ToolResult {
                exit_code: Some(0),
                ..ToolResult::new(Status::Exited)
            },
            "out".into(),
        ),
    });
    [Record::Message {
        input: None,
        message,
    }]
    .into_iter()
    .chain(results)
    .collect()
}

#[test]
fn opening_a_block_keeps_its_header_where_the_reader_clicked_it() {
    let mut records = vec![Record::Message {
        input: None,
        message: Message::text(Role::User, "go".into()),
    }];
    records.extend(calls(12));
    for tail in ["answer", "tail one", "tail two"] {
        records.push(Record::Message {
            input: None,
            message: Message::text(Role::Assistant, tail.into()),
        });
    }
    let mut core = seeded(&records, WINDOW_BYTES);
    let mut local = Local {
        width: 40,
        height: 12,
        ..Local::default()
    };
    let first = core.frame(&mut local, Moment::default(), &Program::default());
    let screen = (first.rows.iter())
        .position(|line| line.text().starts_with(" ▸ 12 calls"))
        .expect("the folded header is on screen");
    let header = (core.folds.keys()).next().copied().unwrap();
    let key = core.fold_key(header).unwrap();
    assert_eq!(core.row_click(header), Action::Relay);
    // The terminal holds the clicked row across the block's reshape.
    local.hold = Some((key, screen));
    refill(&mut core, &records);
    let second = core.frame(&mut local, Moment::default(), &Program::default());
    let at = (second.rows.iter())
        .position(|line| line.text().starts_with(" ▾ 12 calls"))
        .expect("the open header is on screen");
    assert_eq!(at, screen, "the header stays under the reader's click");
    assert!(
        (second.rows.iter()).any(|line| line.text().contains("echo 0")),
        "the opened block reaches the click: {:?}",
        second.rows.iter().map(Line::text).collect::<Vec<_>>()
    );
    // And folding it again keeps the same place.
    let opened = core.fold_key(header).or_else(|| {
        (core.body.iter())
            .find(|row| row.text().starts_with(" ▾ 12 calls"))
            .and_then(|row| core.fold_key(row.id))
    });
    let opened = opened.unwrap();
    let header = (core.body.iter())
        .find(|row| row.text().starts_with(" ▾ 12 calls"))
        .unwrap()
        .id;
    assert_eq!(core.row_click(header), Action::Relay);
    local.hold = Some((opened, at));
    refill(&mut core, &records);
    let third = core.frame(&mut local, Moment::default(), &Program::default());
    let folded = (third.rows.iter())
        .position(|line| line.text().starts_with(" ▸ 12 calls"))
        .expect("the folded header is on screen");
    assert_eq!(folded, screen, "folding keeps the header in place too");
}

/// A window whose newest block still runs: `answered` of its calls have their
/// records folded, and the rest only what the view heard. `records` begins with
/// the prompt, then the message whose calls the block holds, then its results.
fn running(records: &[Record], answered: usize) -> Core {
    let mut core = Core {
        display: Some(([7, 9], 0, 0)),
        ..Core::default()
    };
    let shown = 2 + answered;
    for record in &records[..shown] {
        core.followed_record(record.clone(), 100, Moment::default());
    }
    core
}
fn go() -> Record {
    Record::Message {
        input: None,
        message: Message::text(Role::User, "go".into()),
    }
}
fn tail(core: &Core) -> Vec<String> {
    (core.tail(Moment::default()).iter())
        .map(Row::text)
        .collect()
}

#[test]
fn a_running_block_with_no_answer_turns_itself_and_reads_no_record() {
    let mut records = vec![go()];
    records.extend(calls(2));
    let mut core = running(&records, 0);
    assert_eq!(tail(&core), ["", " ▸ 2 calls"]);
    assert_eq!(core.row_click(crate::state::LIVE_HEADER), Action::Relay);
    assert!(
        core.detail_query().is_none(),
        "the owner holds no record of a call that has yet to answer"
    );
    let body = texts(&core);
    assert!(
        body.iter().any(|row| row.starts_with(" ▾ 2 calls")),
        "{body:?}"
    );
    let calls = tail(&core);
    assert_eq!(calls.len(), 2, "the calls run under it: {calls:?}");
    assert!(calls[0].contains("echo 0") && calls[1].contains("echo 1"));
    // The header the click put in the window folds the block again.
    let header = *core.folds.keys().next().unwrap();
    assert_eq!(core.row_click(header), Action::Relay);
    assert_eq!(tail(&core), [" ▸ 2 calls"]);
    assert!(texts(&core).iter().all(|row| !row.contains("call")));
}

#[test]
fn a_running_block_with_answered_calls_reads_them_back_after_the_window() {
    let mut records = vec![go()];
    records.extend(calls(2));
    let mut core = running(&records, 1);
    assert_eq!(core.row_click(crate::state::LIVE_HEADER), Action::Relay);
    let query = core
        .detail_query()
        .expect("a read of the block's records")
        .clone();
    refill(&mut core, &records);
    let body = texts(&core);
    let header = (body.iter().position(|row| row.starts_with(" ▾ 2 calls")))
        .unwrap_or_else(|| panic!("the block opens: {body:?}"));
    assert_eq!(
        body.len(),
        header + 2,
        "nothing follows the block: {body:?}"
    );
    assert!(body[header + 1].contains("echo 0"), "{body:?}");
    assert!(
        !body.iter().any(|row| row.contains("echo 1")),
        "a call that has yet to answer is no record: {body:?}"
    );
    assert!(core.opened.contains(&query.key));
    // The last call answers: its row joins the open block under the same
    // header, and the block folds back into that header.
    core.followed_record(records[3].clone(), 200, Moment::default());
    let body = texts(&core);
    assert!(body.iter().any(|row| row.contains("echo 1")), "{body:?}");
    assert!(
        body.iter().any(|row| row.starts_with(" ▾ 2 calls")),
        "{body:?}"
    );
    let header = *core.folds.keys().next().unwrap();
    assert_eq!(core.row_click(header), Action::Relay);
    refill(&mut core, &records);
    assert!(texts(&core).iter().any(|row| row.starts_with(" ▸ 2 calls")));
}
