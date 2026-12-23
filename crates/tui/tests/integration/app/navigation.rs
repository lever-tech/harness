//! The history scrolls by lines, screens, ends and prompts.
use super::*;

/// The block the screen begins with: its head rows, top to bottom. This is
/// the block a person is reading, and what a prompt jump steps from.
pub(super) fn begins(app: &mut App) -> Vec<String> {
    let lines = app.screen(0).lines;

    (lines.iter())
        .map(Line::text)
        .skip_while(String::is_empty)
        .take_while(|text| !text.is_empty() && !text.starts_with('─'))
        .collect()
}

/// Populate enough prompts to move beyond the initial viewport.
pub(super) fn many_prompts() -> App {
    let mut app = following();

    for turn in 1..=5 {
        let records = [
            started(turn),
            user(&format!("prompt {turn}")),
            answer("reply"),
            done(turn),
        ];
        for (offset, record) in records.into_iter().enumerate() {
            app.handle(recorded((turn - 1) * 4 + offset as u64, record), 0);
        }
    }
    text(&mut app);
    app
}

/// Two prompts answered at length: enough history that a jump can bring
/// either prompt to the top of the screen.
fn tall() -> App {
    let mut app = following();
    let reply = |name: &str| {
        (1..=16)
            .map(|row| format!("{name} row {row}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let records = [
        started(1),
        user("one"),
        answer(&reply("first")),
        done(1),
        started(2),
        user("two\nlines"),
        answer(&reply("second")),
        done(2),
    ];

    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    text(&mut app);

    app
}

/// A prompt jump puts the prompt at the top of the screen, past replies and
/// past a wrapped prompt's own second line.
#[test]
fn prompt_jumps_skip_replies_and_do_not_stop_on_a_prompts_second_line() {
    let mut app = tall();
    press(&mut app, key("ctrl+home"));
    assert_eq!(begins(&mut app), ["one"]);

    press(&mut app, key("ctrl+pagedown"));
    assert_eq!(begins(&mut app), ["two", "lines"]);

    // There is no prompt after the last one: the screen stays where it is.
    press(&mut app, key("ctrl+pagedown"));
    assert_eq!(begins(&mut app), ["two", "lines"]);

    press(&mut app, key("ctrl+pageup"));
    assert_eq!(begins(&mut app), ["one"]);
}

/// Six prompts answered at length: more history than the screen holds.
fn chatty() -> App {
    let mut app = following();

    for turn in 1..=6 {
        let reply = (1..=3)
            .map(|row| format!("reply {turn} row {row}"))
            .collect::<Vec<_>>()
            .join("\n");
        let records = [
            started(turn),
            user(&format!("prompt {turn}")),
            answer(&reply),
            done(turn),
        ];
        for (offset, record) in records.into_iter().enumerate() {
            app.handle(recorded((turn - 1) * 4 + offset as u64, record), 0);
        }
    }
    text(&mut app);

    app
}

/// Every prompt jump advances: the prompt it lands on is the block being
/// read, so the next jump starts after it and never stalls. Where the far
/// end of the history cannot bring it to the top, it is still the one read.
#[test]
fn prompt_jumps_advance_past_the_prompt_the_screen_begins_with() {
    let mut app = chatty();
    press(&mut app, key("ctrl+home"));
    assert_eq!(begins(&mut app), ["prompt 1"]);

    // A jump lands on the next prompt, and it is the one being read.
    press(&mut app, key("ctrl+pagedown"));
    assert_eq!(begins(&mut app), ["prompt 2"]);
    assert_eq!(read_here(&mut app).as_deref(), Some("prompt 2"));

    for prompt in ["prompt 3", "prompt 4", "prompt 5", "prompt 6"] {
        press(&mut app, key("ctrl+pagedown"));
        assert_eq!(read_here(&mut app).as_deref(), Some(prompt));
    }

    // Past the last prompt the jump stalls nowhere and loses nothing.
    press(&mut app, key("ctrl+pagedown"));
    assert_eq!(read_here(&mut app).as_deref(), Some("prompt 6"));

    // And back is the prompt just before the one read, not one further back.
    press(&mut app, key("ctrl+pageup"));
    assert_eq!(read_here(&mut app).as_deref(), Some("prompt 5"));
}

/// Lines, screens and ends each move the history by what they say, and none
/// of them takes the keys out of the draft.
#[test]
fn the_history_moves_by_a_line_a_screen_its_end_and_its_beginning() {
    let mut app = chatty();
    press(&mut app, key("ctrl+home"));
    assert_eq!(begins(&mut app), ["prompt 1"]);

    // A line at a time: two rows of the prompt went by, and what it said is
    // what the screen begins with no more.
    press(&mut app, key("ctrl+down"));
    press(&mut app, key("ctrl+down"));
    let rows: Vec<String> = (app.screen(0).lines.iter()).map(Line::text).collect();
    assert_eq!(&rows[..2], ["reply 1 row 1", "reply 1 row 2"], "{rows:?}");

    press(&mut app, key("ctrl+up"));
    let rows: Vec<String> = (app.screen(0).lines.iter()).map(Line::text).collect();
    assert_eq!(rows[0], "", "the row between two blocks is back: {rows:?}");
    assert_eq!(rows[1], "reply 1 row 1", "{rows:?}");

    press(&mut app, key("ctrl+up"));
    assert_eq!(begins(&mut app), ["prompt 1"], "one line back");

    press(&mut app, key("pagedown"));
    assert_ne!(begins(&mut app), ["prompt 1"], "a screen down");

    press(&mut app, key("pageup"));
    assert_eq!(begins(&mut app), ["prompt 1"], "a screen back");

    press(&mut app, key("ctrl+end"));
    let end: Vec<String> = app.screen(0).lines.iter().map(Line::text).collect();
    assert!(
        end.iter().any(|line| line.contains("prompt 6")),
        "the newest is in sight: {end:?}"
    );

    press(&mut app, key("ctrl+home"));
    assert_eq!(begins(&mut app), ["prompt 1"]);

    assert_eq!(app.focus(), Focus::Composer);
}

/// The owner's answer to the read under `tag`.
fn page(app: &mut App, tag: u64, from: u64, records: Vec<Arc<Record>>) -> Vec<Intent> {
    let session = "root".into();
    let page = Down::Page {
        tag,
        session,
        from,
        records,
    };
    app.handle(Occurrence::Down(page), 0)
}

/// A 4-record turn.
fn turn_page(turn: u64, prompt: &str, reply: &str) -> Vec<Arc<Record>> {
    [started(turn), user(prompt), answer(reply), done(turn)]
        .into_iter()
        .map(|record| Arc::new(serde_json::from_value(record).unwrap()))
        .collect()
}

/// A 4-record turn with no user prompt (e.g., assistant tool turn).
fn tool_only_page(turn: u64, call_id: &str) -> Vec<Arc<Record>> {
    let call = serde_json::json!({
        "role": "assistant",
        "tool_calls": [{
            "id": call_id,
            "type": "function",
            "function": {"name": "shell", "arguments": "{\"command\":\"ls\"}"},
        }],
    });
    let result = serde_json::json!({
        "role": "tool",
        "tool_call_id": call_id,
        "result": {"status": "exited", "exit_code": 0},
        "content": "ok",
    });
    [started(turn), message(call), message(result), done(turn)]
        .into_iter()
        .map(|record| Arc::new(serde_json::from_value(record).unwrap()))
        .collect()
}

/// Extract the `(tag, before)` of any `Up::Read` intent.
fn read_intent(intents: &[Intent]) -> Option<(u64, u64)> {
    intents.iter().find_map(|intent| match intent {
        Intent::Send(Up::Read { tag, before, .. }) => Some((*tag, *before)),
        _ => None,
    })
}

/// Following a log of `next` records with its newest four, `newest`, read
/// back, and the keys on the history.
fn loaded(next: u64, newest: Vec<Arc<Record>>) -> App {
    let mut app = super::app();
    app.open();
    let (tag, before) = read_intent(&app.handle(head(next), 0)).expect("initial page");
    assert_eq!(before, next);
    page(&mut app, tag, next - 4, newest);
    text(&mut app);
    app
}

/// The earlier page a `ctrl+home` asks for.
fn home(app: &mut App) -> Option<(u64, u64)> {
    read_intent(&press(app, key("ctrl+home")))
}

/// The earlier page a `ctrl+pageup` asks for when no prompt is loaded above.
fn prev(app: &mut App) -> Option<(u64, u64)> {
    read_intent(&press(app, key("ctrl+pageup")))
}

/// Moving before the first loaded prompt requests one earlier page, not a duplicate.
#[test]
fn the_previous_jump_at_the_first_loaded_prompt_reads_earlier_history() {
    let mut app = app();
    app.open();
    let read = Up::Read {
        tag: 2,
        session: "root".into(),
        before: 8,
        limit: 8,
    };
    assert_eq!(app.handle(head(8), 0), [Intent::Send(read), files(3)]);
    page(&mut app, 2, 4, turn_page(2, "loaded", "reply"));
    text(&mut app);
    press(&mut app, key("ctrl+pagedown"));
    assert_eq!(begins(&mut app), ["loaded"]);

    assert_eq!(prev(&mut app), Some((4, 4)));
    press(&mut app, key("ctrl+pageup"));
    assert_eq!(begins(&mut app), ["loaded"]);

    page(&mut app, 4, 0, turn_page(1, "earlier", "old reply"));
    text(&mut app);
    press(&mut app, key("ctrl+pageup"));
    assert_eq!(begins(&mut app), ["earlier"]);
}

/// A single `ctrl+home` pages continuously back to record 0 and lands on the
/// first block.
#[test]
fn the_beginning_pages_continuously_to_record_zero() {
    let mut app = loaded(16, turn_page(4, "prompt 4", "reply 4"));

    let (mut tag, from) = home(&mut app).expect("page 8..12");
    assert_eq!(from, 12);
    for (turn, from) in [(3, 8), (2, 4)] {
        let records = turn_page(turn, "prompt", "reply");
        let read = read_intent(&page(&mut app, tag, from, records));
        (tag, _) = read.expect("the next page without another key");
    }

    let intents = page(&mut app, tag, 0, turn_page(1, "prompt 1", "reply 1"));
    assert_eq!(read_intent(&intents), None);
    assert_eq!(begins(&mut app), ["prompt 1"]);
}

/// Any input, a lost connection, or another session shown cancels reading
/// back to the beginning, though the view is only put away; search reads
/// back on its own, one page at a time.
#[test]
fn paging_back_to_the_start_is_cancelled_by_input_a_loss_or_a_switch() {
    let cancels: [fn(&mut App); 3] = [
        |app| drop(press(app, char('j'))),
        |app| drop(app.handle(Occurrence::Paste("x".into()), 0)),
        |app| drop(app.handle(Occurrence::Lost(None), 10)),
    ];
    for cancel in cancels {
        let mut app = loaded(16, turn_page(4, "prompt 4", "reply 4"));
        let (tag, _) = home(&mut app).expect("page 8..12");
        cancel(&mut app);
        let intents = page(&mut app, tag, 8, turn_page(3, "prompt 3", "reply 3"));
        assert_eq!(read_intent(&intents), None);
    }

    // A fork asked for before, made while the view pages back.
    let mut app = loaded(16, turn_page(4, "prompt 4", "reply 4"));
    press(&mut app, control('p'));
    kind(&mut app, "fork");
    let [Intent::Send(Up::Fork { tag: forked, .. })] = enter(&mut app)[..] else {
        panic!("a fork asked for");
    };
    let (tag, _) = home(&mut app).expect("page 8..12");
    let made = Down::Created {
        tag: forked,
        session: "copy".into(),
    };
    app.handle(Occurrence::Down(made), 0);
    assert_eq!(app.session(), "copy");
    let intents = page(&mut app, tag, 8, turn_page(3, "prompt 3", "reply 3"));
    assert_eq!(read_intent(&intents), None);

    let mut app = loaded(16, turn_page(4, "prompt 4", "reply 4"));
    let (tag, _) = home(&mut app).expect("page 8..12");
    press(&mut app, key("ctrl+r"));
    assert_eq!(app.focus(), Focus::Menu);
    let read = read_intent(&page(&mut app, tag, 8, turn_page(3, "prompt 3", "reply 3")));
    let (tag, from) = read.expect("search reads the next page");
    assert_eq!(from, 8);

    // And goes on to the first record, one page at a time.
    let read = read_intent(&page(&mut app, tag, 4, turn_page(2, "prompt 2", "reply 2")));
    let (tag, from) = read.expect("the search goes on reading back");
    assert_eq!(from, 4);
    let intents = page(&mut app, tag, 0, turn_page(1, "prompt 1", "reply 1"));
    assert_eq!(read_intent(&intents), None);
}

/// A single `ctrl+pageup` keeps paging across pages without prompts until a
/// prompt arrives, then shows it and stops.
#[test]
fn prev_prompt_pages_across_tool_only_pages_until_target_arrives() {
    let mut app = loaded(12, turn_page(3, "latest prompt", "latest reply"));
    press(&mut app, key("ctrl+pagedown"));
    assert_eq!(begins(&mut app), ["latest prompt"]);

    let (tag, from) = prev(&mut app).expect("page 4..8");
    assert_eq!(from, 8);
    let read = read_intent(&page(&mut app, tag, 4, tool_only_page(2, "c2")));
    let (tag, from) = read.expect("page 0..4");
    assert_eq!(from, 4);

    let intents = page(
        &mut app,
        tag,
        0,
        turn_page(1, "earlier prompt", "earlier reply"),
    );
    assert_eq!(read_intent(&intents), None);
    assert_eq!(begins(&mut app), ["earlier prompt"]);
}

/// Scrolling up prefetches an earlier page once within one screen of row 0,
/// before actually hitting row 0.
#[test]
fn scroll_up_prefetches_one_screen_before_row_zero() {
    // A tall reply (~35 rows) so row 0 is more than one screen above the bottom.
    let tall: Vec<String> = (1..=35).map(|n| format!("line {n}")).collect();
    let mut app = loaded(8, turn_page(2, "prompt 2", &tall.join("\n")));

    // One line up is still more than a screen from row 0.
    assert_eq!(read_intent(&press(&mut app, key("ctrl+up"))), None);

    let fetched = (0..3).find_map(|_| read_intent(&press(&mut app, key("pageup"))));
    let (_, from) = fetched.expect("prefetch triggered before row 0");
    assert_eq!(from, 4);
}

/// `ctrl+home` when `first == 0` issues no read; `ctrl+pageup` stops cleanly
/// at `first == 0` when no earlier prompt exists; an empty `Down::Page` stops
/// paging.
#[test]
fn fetch_edge_cases_stop_cleanly_without_looping() {
    let mut app = many_prompts();
    assert_eq!(home(&mut app), None);
    assert_eq!(begins(&mut app), ["prompt 1"]);

    let mut app = loaded(8, turn_page(2, "only prompt", "reply"));
    press(&mut app, key("ctrl+pagedown"));
    assert_eq!(begins(&mut app), ["only prompt"]);
    let (tag, from) = prev(&mut app).expect("page 0..4");
    assert_eq!(from, 4);
    let intents = page(&mut app, tag, 0, tool_only_page(1, "c1"));
    assert_eq!(read_intent(&intents), None);

    let mut app = loaded(12, turn_page(3, "prompt 3", "reply 3"));
    let (tag, from) = home(&mut app).expect("page 4..8");
    assert_eq!(from, 8);
    assert_eq!(read_intent(&page(&mut app, tag, 4, Vec::new())), None);
}

/// A key that scrolls up moves the screen at every step, even where the last
/// block is a single row and the screen is at the end of the history.
#[test]
fn ctrl_y_scrolls_up_past_the_bottom_block() {
    for bottom_text in ["single-line tail", "two-line tail 1\ntwo-line tail 2"] {
        let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 12).unwrap();
        app.open();
        app.handle(head(0), 0);
        let mut records = vec![started(1), user("top prompt")];
        for i in 1..=12 {
            records.push(answer(&format!("reply block {i}")));
        }
        records.push(answer(bottom_text));
        records.push(done(1));
        for (seq, record) in records.into_iter().enumerate() {
            app.handle(recorded(seq as u64, record), 0);
        }

        let _ = app.screen(0);
        let before = app.screen(0);
        assert!(before.lines.iter().any(|line| line.text().contains("tail")));

        let mut previous: Vec<_> = before.lines.iter().map(Line::text).collect();
        for step in 0..3 {
            press(&mut app, key("ctrl+up"));
            let after: Vec<_> = app.screen(0).lines.iter().map(Line::text).collect();
            assert_ne!(
                after, previous,
                "Ctrl+Y stalled at step {step} for `{bottom_text}`: {after:?}"
            );
            previous = after;
        }
    }
}
