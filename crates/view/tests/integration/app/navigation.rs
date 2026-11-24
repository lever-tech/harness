//! Prompt motion is observed through the selected screen text.
use super::*;
use lh_front::line::Style;

/// Read the content the screen paints as selected, without inspecting the outline.
pub(super) fn selected(app: &mut App) -> Vec<String> {
    app.screen(0)
        .lines
        .into_iter()
        .filter_map(|line| {
            let text: String = line
                .spans
                .into_iter()
                .filter(|(style, _)| *style == Style::Selection)
                .map(|(_, text)| text)
                .collect();
            (!text.is_empty()).then_some(text)
        })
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
    press(&mut app, Key::new(Code::Esc));
    app
}

/// Prompt motion skips replies and treats a wrapped prompt as one block.
#[test]
fn prompt_jumps_skip_replies_and_do_not_stop_on_a_prompts_second_line() {
    let mut app = talked();
    press(&mut app, Key::new(Code::Esc));
    text(&mut app);
    kind(&mut app, "gg");
    assert_eq!(selected(&mut app), ["one"]);

    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["two", "lines"]);
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["two", "lines"]);
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["one"]);

    kind(&mut app, "j");
    assert_eq!(selected(&mut app), ["first"]);
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["two", "lines"]);
}

/// Counts repeat prompt motion and each destination is brought into view.
#[test]
fn counted_prompt_jumps_reveal_the_target_beyond_the_viewport() {
    let mut app = many_prompts();
    kind(&mut app, "gg");
    assert_eq!(selected(&mut app), ["prompt 1"]);

    kind(&mut app, "3]]");
    assert_eq!(selected(&mut app), ["prompt 4"]);
    kind(&mut app, "2[[");
    assert_eq!(selected(&mut app), ["prompt 2"]);
    kind(&mut app, "99999]]");
    assert_eq!(selected(&mut app), ["prompt 5"]);
}

/// Without a cursor, the direction chooses the first or last loaded prompt.
#[test]
fn prompt_jumps_can_start_without_a_history_cursor() {
    let mut app = many_prompts();
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["prompt 5"]);

    let mut empty = following();
    press(&mut empty, Key::new(Code::Esc));
    text(&mut empty);
    kind(&mut empty, "]][[");
    assert!(selected(&mut empty).is_empty());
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
    press(&mut app, Key::new(Code::Esc));
    app
}

/// Presses `key` twice, as `g g` or `[ [`, and returns the read it asks for.
fn twice(app: &mut App, key: char) -> Option<(u64, u64)> {
    assert!(press(app, char(key)).is_empty());
    read_intent(&press(app, char(key)))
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
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["loaded"]);

    assert_eq!(twice(&mut app, '['), Some((4, 4)));
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["loaded"]);

    page(&mut app, 4, 0, turn_page(1, "earlier", "old reply"));
    text(&mut app);
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["earlier"]);
}

/// A single `g g` pages continuously back to record 0 and lands on the first block.
#[test]
fn gg_pages_continuously_to_record_zero() {
    let mut app = loaded(16, turn_page(4, "prompt 4", "reply 4"));

    let (mut tag, from) = twice(&mut app, 'g').expect("page 8..12");
    assert_eq!(from, 12);
    for (turn, from) in [(3, 8), (2, 4)] {
        let records = turn_page(turn, "prompt", "reply");
        let read = read_intent(&page(&mut app, tag, from, records));
        (tag, _) = read.expect("the next page without another key");
    }

    let intents = page(&mut app, tag, 0, turn_page(1, "prompt 1", "reply 1"));
    assert_eq!(read_intent(&intents), None);
    assert_eq!(selected(&mut app), ["prompt 1"]);
}

/// Any input, a lost connection, or another session shown cancels a `g g`
/// in flight, though the view is only put away; search reads back on its
/// own, one page at a time.
#[test]
fn paging_back_to_the_start_is_cancelled_by_input_a_loss_or_a_switch() {
    let cancels: [fn(&mut App); 3] = [
        |app| drop(press(app, char('j'))),
        |app| drop(app.handle(Occurrence::Paste("x".into()), 0)),
        |app| drop(app.handle(Occurrence::Lost(None), 10)),
    ];
    for cancel in cancels {
        let mut app = loaded(16, turn_page(4, "prompt 4", "reply 4"));
        let (tag, _) = twice(&mut app, 'g').expect("page 8..12");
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
    let (tag, _) = twice(&mut app, 'g').expect("page 8..12");
    let made = Down::Created {
        tag: forked,
        session: "copy".into(),
    };
    app.handle(Occurrence::Down(made), 0);
    assert_eq!(app.session(), "copy");
    let intents = page(&mut app, tag, 8, turn_page(3, "prompt 3", "reply 3"));
    assert_eq!(read_intent(&intents), None);

    let mut app = loaded(16, turn_page(4, "prompt 4", "reply 4"));
    let (tag, _) = twice(&mut app, 'g').expect("page 8..12");
    press(&mut app, char('/'));
    assert_eq!(app.focus(), Focus::Menu);
    let read = read_intent(&page(&mut app, tag, 8, turn_page(3, "prompt 3", "reply 3")));
    let (tag, from) = read.expect("search reads the next page");
    assert_eq!(from, 8);
    press(&mut app, Key::new(Code::Esc));
    let intents = page(&mut app, tag, 4, turn_page(2, "prompt 2", "reply 2"));
    assert_eq!(read_intent(&intents), None);
}

/// A single `[ [` keeps paging across pages without prompts until the previous
/// prompt arrives, then selects it and stops.
#[test]
fn prev_prompt_pages_across_tool_only_pages_until_target_arrives() {
    let mut app = loaded(12, turn_page(3, "latest prompt", "latest reply"));
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["latest prompt"]);

    let (tag, from) = twice(&mut app, '[').expect("page 4..8");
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
    assert_eq!(selected(&mut app), ["earlier prompt"]);
}

/// Scrolling up prefetches an earlier page once within one screen of row 0,
/// before actually hitting row 0.
#[test]
fn scroll_up_prefetches_one_screen_before_row_zero() {
    // A tall reply (~35 rows) so row 0 is more than one screen above the bottom.
    let tall: Vec<String> = (1..=35).map(|n| format!("line {n}")).collect();
    let mut app = loaded(8, turn_page(2, "prompt 2", &tall.join("\n")));

    // One line up is still more than a screen from row 0.
    assert_eq!(read_intent(&press(&mut app, control('y'))), None);

    let fetched = (0..3).find_map(|_| read_intent(&press(&mut app, control('u'))));
    let (_, from) = fetched.expect("prefetch triggered before row 0");
    assert_eq!(from, 4);
}

/// `g g` when `first == 0` issues no read; `[[` stops cleanly at `first == 0`
/// when no earlier prompt exists; an empty `Down::Page` stops paging.
#[test]
fn fetch_edge_cases_stop_cleanly_without_looping() {
    let mut app = many_prompts();
    assert_eq!(twice(&mut app, 'g'), None);
    assert_eq!(selected(&mut app), ["prompt 1"]);

    let mut app = loaded(8, turn_page(2, "only prompt", "reply"));
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["only prompt"]);
    let (tag, from) = twice(&mut app, '[').expect("page 0..4");
    assert_eq!(from, 4);
    let intents = page(&mut app, tag, 0, tool_only_page(1, "c1"));
    assert_eq!(read_intent(&intents), None);

    let mut app = loaded(12, turn_page(3, "prompt 3", "reply 3"));
    let (tag, from) = twice(&mut app, 'g').expect("page 4..8");
    assert_eq!(from, 8);
    assert_eq!(read_intent(&page(&mut app, tag, 4, Vec::new())), None);
}
