//! Portable replay and transcript hit acceptance, moved from the native gate.
//! Inputs and expected rows are literal; no host History, clock or State wrapper.
use crate::{
    line::{Line, Row, Style},
    state::{Action, Core, Local, Program},
    {RowKind, Spacing},
};
use lh_core::{
    conversation::{Call as ToolCall, Message, Role, Status, ToolResult},
    keys::{Code, Key},
    record::Record,
    time::Moment,
};

fn texts(rows: &[Row]) -> Vec<String> {
    rows.iter().map(Row::text).collect()
}

fn local(width: usize) -> Local {
    Local {
        width,
        height: 24,
        ..Local::default()
    }
}

fn record(message: Message) -> Record {
    Record::Message {
        input: None,
        message,
    }
}

fn records(messages: &[Message]) -> Vec<Record> {
    messages.iter().cloned().map(record).collect()
}

/// An assistant message saying `text` and calling shell `commands`.
fn calling(text: &str, commands: &[(&str, &str)]) -> Message {
    let mut reply = Message::text(Role::Assistant, text.into());
    for (id, command) in commands {
        let arguments = serde_json::json!({ "command": command }).to_string();
        reply
            .tool_calls
            .push(ToolCall::shell((*id).into(), arguments));
    }
    reply
}

fn exited(elapsed_ms: Option<u64>) -> ToolResult {
    ToolResult {
        exit_code: elapsed_ms.map(|_| 0),
        elapsed_ms,
        ..ToolResult::new(Status::Exited)
    }
}

/// "go", then a reply that says `text` and calls `command` twice, both
/// results, and "done".
fn two_calls(text: &str, command: &str, elapsed_ms: Option<u64>) -> Vec<Message> {
    vec![
        Message::text(Role::User, "go".into()),
        calling(text, &[("one", command), ("two", command)]),
        Message::tool("one".into(), exited(elapsed_ms), "exit 0".into()),
        Message::tool("two".into(), exited(elapsed_ms), "exit 0".into()),
        Message::text(Role::Assistant, "done".into()),
    ]
}

/// A system prompt then `n` user and assistant pairs.
fn chat(n: usize) -> Vec<Message> {
    let mut messages = vec![Message::text(Role::System, "sys".into())];
    for n in 0..n {
        messages.push(Message::text(Role::User, format!("q{n}")));
        messages.push(Message::text(Role::Assistant, format!("a{n}")));
    }
    messages
}

fn replay(core: &mut Core, local: &mut Local, messages: &[Message]) {
    core.seed_log(local, &records(messages));
}

/// Replays `messages` into a fresh core shown `width` columns wide.
fn replayed(width: usize, messages: &[Message]) -> (Core, Local) {
    let mut core = Core::default();
    let mut local = local(width);
    replay(&mut core, &mut local, messages);
    (core, local)
}

fn click_row(
    core: &mut Core,
    local: &mut Local,
    width: usize,
    text: &str,
    nth: usize,
    records: &[Record],
) -> Action {
    local.width = width;
    local.height = 30;
    let frame = core.frame(local, Moment::default(), &Program::default());
    let row = (frame.rows.iter())
        .position(|line| line.text().starts_with(text))
        .unwrap_or_else(|| panic!("no row starts with {text:?}"));
    let id = local
        .row_id(row + nth)
        .expect("hit belongs to transcript row");
    let action = core.row_click(id);
    super::state::detail_tests::refill(core, records);
    action
}

#[test]
fn one_blank_line_sets_a_call_block_apart_from_the_reply_text() {
    let (core, _) = replayed(60, &two_calls("looking", "run", Some(600)));
    assert_eq!(
        texts(&core.body),
        ["go", "", "looking", "", " ▸ 2 calls 1.2s", "", "done"],
        "a block of calls is set apart from the text on either side"
    );
    // A call block still ends the turn with nothing after it.
    let go = Message::text(Role::User, "go".into());
    let (core, _) = replayed(60, &[go, calling("", &[("one", "true")])]);
    assert_eq!(
        texts(&core.body),
        ["go", "", " ▸ 1 call"],
        "a call is separated from the user message"
    );
}

#[test]
fn a_block_of_calls_folds_into_one_row_and_a_click_opens_it() {
    let messages = two_calls("", "run", Some(600));
    let records = records(&messages);
    // A session opens with the transcript read once, as the view reads
    // it: the row a folded block folds into is the one a click acts on.
    let (mut core, mut local) = replayed(60, &messages);
    let folded = " ▸ 2 calls 1.2s";
    let closed = ["go", "", folded, "", "done"];
    assert_eq!(texts(&core.body), closed);
    let fold = |core: &mut Core| texts(&core.folded(&records).body);
    assert_eq!(fold(&mut core), closed);
    // The row a click lands on opens the block again: the rows it showed
    // come back under it, and its arrow turns over.
    let mut click = |core: &mut Core, text| click_row(core, &mut local, 80, text, 0, &records);
    assert_eq!(click(&mut core, folded), Action::Relay);
    let opened = " ▾ 2 calls 1.2s";
    assert_eq!(
        fold(&mut core),
        [
            "go",
            "",
            opened,
            " ├ $ run  0.6s",
            " └ $ run  0.6s",
            "",
            "done"
        ],
        "opening it shows the rows it folded"
    );
    // A row that folds nothing does what a row of the transcript does,
    // and the opened row folds it again.
    assert_eq!(click(&mut core, " ├ $ run"), Action::None);
    assert_eq!(click(&mut core, opened), Action::Relay);
    assert_eq!(fold(&mut core), closed);
}

#[test]
fn a_wrapped_fold_header_opens_on_a_click() {
    let messages = two_calls("", &"l".repeat(60), None);
    let (mut core, mut local) = replayed(80, &messages);
    let action = click_row(&mut core, &mut local, 8, " ▸ 2", 1, &records(&messages));
    assert_eq!(action, Action::Relay);
    let opened = texts(&core.body).iter().any(|row| row == " ▾ 2 calls");
    assert!(opened, "the block opened");
}

#[test]
fn replay_shows_every_message_and_fills_history() {
    let (mut core, _) = replayed(80, &chat(100));
    let lines = &core.body;
    assert_eq!(lines[0].text(), "q0");
    assert_eq!(lines.last().unwrap().text(), "a99");
    assert!(!lines.iter().any(|line| line.text().contains("not shown")));
    let up = Key::new(Code::Up);
    core.prompt.key(up).unwrap();
    assert_eq!(core.prompt.text, "q99");
    for _ in 0..100 {
        core.prompt.key(up).unwrap();
    }
    assert_eq!(core.prompt.text, "q0");
}

#[test]
fn replay_replaces_what_the_screen_showed_and_asks_for_a_repaint() {
    let mut messages = chat(3);
    let (mut core, mut local) = replayed(80, &messages);
    assert!(local.take_repaint());
    assert_eq!(core.body.last().unwrap().text(), "a2");
    // The two last prompts were dropped: their rows are not added to the
    // old transcript, and the draw is told to replace the screen.
    messages.truncate(3);
    replay(&mut core, &mut local, &messages);
    assert!(local.take_repaint());
    let lines = &core.body;
    assert_eq!(lines.last().unwrap().text(), "a0");
    assert!(!lines.iter().any(|line| line.text().contains("q1")));
}

#[test]
fn replay_shows_calls_without_a_result() {
    let reply = calling("", &[("a", "pwd"), ("b", "ls")]);
    let mut result = Message::text(Role::Tool, "exit 0".into());
    result.tool_call_id = Some("a".into());
    let messages = [Message::text(Role::User, "q".into()), reply, result];
    let mut records = records(&messages);
    records.push(Record::Done {
        outcome: None,
        error: Some("Cancelled".into()),
        detail: None,
        at: None,
        ms: 0,
        at_ms: None,
    });
    let mut core = Core::default();
    let mut local = local(80);
    core.seed_log(&mut local, &records);
    // The call the turn left without a result is the block's, before the
    // turn's end, and opening the block shows it.
    let closed = texts(&core.body);
    assert_eq!(closed[..3], ["q", "", " ▸ 2 calls"]);
    let end = closed.last().unwrap().clone();
    assert!(end.starts_with("cancelled"), "{closed:?}");
    click_row(&mut core, &mut local, 80, " ▸ 2 calls", 0, &records);
    let lines = texts(&core.body);
    let pending = |text: &str| {
        let line = lines.iter().find(|line| line.starts_with(text));
        line.unwrap().contains("  no result")
    };
    assert!(pending(" └ $ ls") && !pending(" ├ $ pwd"), "{lines:?}");
    assert_eq!(
        lines.iter().filter(|line| **line == end).count(),
        1,
        "{lines:?}"
    );
}

#[test]
fn the_newest_user_messages_first_row_is_the_one_the_top_pins() {
    let row = |text: &str| Line::raw(Style::Plain, text.into());
    let ask = |core: &mut Core, text: &str| {
        core.block_row(
            Spacing::User,
            RowKind::User,
            Line::raw(Style::User, text.into()),
        )
    };
    let reply =
        |core: &mut Core, text: &str| core.block_row(Spacing::Text, RowKind::Paragraph, row(text));
    let mut core = Core::default();
    let mut local = local(40);
    core.row(row("first"));
    core.row(Line(Vec::new()));
    ask(&mut core, "one");
    ask(&mut core, "one more line");
    reply(&mut core, "reply");
    local.wrap(&core);
    // The message's first row, not its last: a two-line message is one
    // message, and its second line is not where it begins.
    assert_eq!((core.user_row, local.user_screen), (Some(2), Some(2)));
    // Nothing to pin while the row is in sight; once it is above the
    // viewport, the frame pins it; a view of one row has no room to pin
    // anything over it.
    for (top, pinned) in [(5, None), (3, None), (2, Some(2)), (1, None)] {
        assert_eq!(crate::state::sticky_at(Some(2), 5, top, 0), pinned, "{top}");
    }
    // A later message takes its place, and a new one after it again.
    core.row(Line(Vec::new()));
    ask(&mut core, "two");
    reply(&mut core, "reply");
    local.wrap(&core);
    assert_eq!(core.user_row, Some(7), "the new message, after its blank");
    assert_eq!(local.user_screen, Some(7));
    // A width change wraps the rows again and finds it there.
    local.width = 20;
    local.wrap(&core);
    assert_eq!((local.user_screen, local.row_total), (Some(7), 10));
    // A row the budget pushes out takes its message with it.
    let mut core = Core::new(lh_core::meta::Meta::default(), 2);
    let mut local = self::local(40);
    ask(&mut core, "gone");
    local.wrap(&core);
    assert_eq!(local.user_screen, Some(0));
    reply(&mut core, "next");
    local.wrap(&core);
    assert_eq!(core.user_row, None, "the message left with its row");
    assert_eq!(local.user_screen, None);
}

#[test]
fn a_changed_banner_replaces_the_rows_the_view_opens_with() {
    let row = |text: &str| Line::new(Style::Plain, text);
    let lines = |rows: &[Line]| -> Vec<String> { rows.iter().map(Line::text).collect() };
    let mut core = Core::default();
    core.block_row(Spacing::Text, RowKind::Paragraph, row("q0"));
    core.block_row(Spacing::Text, RowKind::Paragraph, row("q1"));
    let mut local = Local {
        head: vec![row("small"), Line(Vec::new())],
        ..local(40)
    };
    // The one-row banner gives way to the three-row form, and the
    // transcript under it keeps its place.
    local.wrap(&core);
    assert_eq!(local.head_rows.len(), 2);
    assert_eq!(
        local.row_total, 2,
        "the body is the core's, not the banner's"
    );
    local.head = vec![row("a"), row("b"), row("c"), Line(Vec::new())];
    local.wrap(&core);
    assert_eq!(lines(&local.head_rows), ["a", "b", "c", ""]);
    let body = local.cache.visible(&core.body, 0..local.row_total);
    assert_eq!(lines(&body), ["q0", "q1"]);
}

#[test]
fn finished_tool_logs_leave_wrapping_to_the_view() {
    let description = "Check phase-event transport compatibility, tool-output detection, cancellation handling, and existing model test support.";
    for width in [1, 20, 70, 120] {
        let mut core = Core::default();
        let reply = calling("", &[("one", description)]);
        core.record_event(record(reply), Moment::default());
        // The block's header stands in the live rows while the call runs;
        // opened, it shows the call when it finishes.
        assert!(core.body.is_empty());
        assert_eq!(texts(&core.tail(Moment::default())), [" ▸ 1 call"]);
        assert_eq!(core.row_click(crate::state::LIVE_HEADER), Action::Relay);
        let result = Message::tool("one".into(), exited(Some(100)), String::new());
        core.record_event(record(result), Moment::default());
        // The row is one line whatever the width: the view breaks it, not
        // the log.
        let finished = &core.body;
        assert_eq!(finished.len(), 2, "{width}");
        assert_eq!(finished[0].text(), " ▾ 1 call 0.1s");
        let line = finished[1].text();
        assert!(line.contains(&format!(" └ $ {description}")), "{line:?}");
        assert!(line.contains("0.1s"), "{line:?}");
        let wraps = finished[1].line.wrap(width).len() > 1;
        assert!(wraps || width == 120, "{width}");
    }
}
