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

/// Moving before the first loaded prompt requests one earlier page, not a duplicate.
#[test]
fn the_previous_jump_at_the_first_loaded_prompt_reads_earlier_history() {
    let mut app = app();
    app.open();
    assert_eq!(
        app.handle(head(8), 0),
        [
            Intent::Send(Up::Read {
                tag: 2,
                session: "root".into(),
                before: 8,
                limit: 8,
            }),
            files(3)
        ]
    );
    let records = [started(2), user("loaded"), answer("reply"), done(2)];
    app.handle(
        Occurrence::Down(Down::Page {
            tag: 2,
            session: "root".into(),
            from: 4,
            records: records
                .into_iter()
                .map(|record| Arc::new(serde_json::from_value(record).unwrap()))
                .collect(),
        }),
        0,
    );
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["loaded"]);

    assert!(press(&mut app, char('[')).is_empty());
    assert_eq!(
        press(&mut app, char('[')),
        [Intent::Send(Up::Read {
            tag: 4,
            session: "root".into(),
            before: 4,
            limit: 4,
        })]
    );
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["loaded"]);

    let records = [started(1), user("earlier"), answer("old reply"), done(1)];
    app.handle(
        Occurrence::Down(Down::Page {
            tag: 4,
            session: "root".into(),
            from: 0,
            records: records
                .into_iter()
                .map(|record| Arc::new(serde_json::from_value(record).unwrap()))
                .collect(),
        }),
        0,
    );
    text(&mut app);
    kind(&mut app, "[[");
    assert_eq!(selected(&mut app), ["earlier"]);
}

/// Helper to build a 4-record turn page.
fn turn_page(turn: u64, prompt: &str, reply: &str) -> Vec<Arc<Record>> {
    [started(turn), user(prompt), answer(reply), done(turn)]
        .into_iter()
        .map(|record| Arc::new(serde_json::from_value(record).unwrap()))
        .collect()
}

/// Helper to build a 4-record page with no user prompt (e.g., assistant tool turn).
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

/// Extract the `(tag, from)` of any `Up::Read` intent.
fn read_intent(intents: &[Intent]) -> Option<(u64, u64)> {
    intents.iter().find_map(|intent| match intent {
        Intent::Send(Up::Read { tag, before, .. }) => Some((*tag, *before)),
        _ => None,
    })
}

/// A single `g g` pages continuously back to record 0 and lands on the first block.
#[test]
fn gg_pages_continuously_to_record_zero_and_cancels_on_other_navigation() {
    let mut app = app();
    app.open();
    let (tag, before) = read_intent(&app.handle(head(16), 0)).expect("initial page");
    assert_eq!(before, 16);

    // Deliver the newest page (records 12..16).
    let intents = app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 12,
            records: turn_page(4, "prompt 4", "reply 4"),
        }),
        0,
    );
    assert_eq!(read_intent(&intents), None);

    text(&mut app);
    press(&mut app, Key::new(Code::Esc));

    // Single `g g` starts continuous fetching back to record 0.
    assert!(press(&mut app, char('g')).is_empty());
    let (tag, from) = read_intent(&press(&mut app, char('g'))).expect("page 8..12");
    assert_eq!(from, 12);

    // Page 8..12 arrives -> immediately requests 4..8 without another keypress.
    let (tag, from) = read_intent(&app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 8,
            records: turn_page(3, "prompt 3", "reply 3"),
        }),
        0,
    ))
    .expect("page 4..8");
    assert_eq!(from, 8);

    // Page 4..8 arrives -> immediately requests 0..4.
    let (tag, from) = read_intent(&app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 4,
            records: turn_page(2, "prompt 2", "reply 2"),
        }),
        0,
    ))
    .expect("page 0..4");
    assert_eq!(from, 4);

    // Page 0..4 arrives -> reaches record 0, stops fetching, and selects prompt 1.
    let intents = app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 0,
            records: turn_page(1, "prompt 1", "reply 1"),
        }),
        0,
    );
    assert_eq!(read_intent(&intents), None);
    assert_eq!(selected(&mut app), ["prompt 1"]);

    // Now verify cancellation: another navigation key cancels an in-flight `g g`.
    let mut app = super::app();
    app.open();
    let (tag, _) = read_intent(&app.handle(head(16), 0)).expect("initial page");
    app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 12,
            records: turn_page(4, "prompt 4", "reply 4"),
        }),
        0,
    );
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));

    assert!(press(&mut app, char('g')).is_empty());
    let (tag, from) = read_intent(&press(&mut app, char('g'))).expect("page 8..12");
    assert_eq!(from, 12);

    // Pressing `j` cancels `Fetch::First`.
    press(&mut app, char('j'));

    // When the in-flight page arrives, no further `Up::Read` is issued.
    let intents = app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 8,
            records: turn_page(3, "prompt 3", "reply 3"),
        }),
        0,
    );
    assert_eq!(read_intent(&intents), None);
}

/// A single `[ [` keeps paging across pages without prompts until the previous
/// prompt arrives, then selects it and stops.
#[test]
fn prev_prompt_pages_across_tool_only_pages_until_target_arrives() {
    let mut app = app();
    app.open();
    let (tag, from) = read_intent(&app.handle(head(12), 0)).expect("initial page");
    assert_eq!(from, 12);

    app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 8,
            records: turn_page(3, "latest prompt", "latest reply"),
        }),
        0,
    );
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["latest prompt"]);

    // Single `[[` asks for page 4..8.
    assert!(press(&mut app, char('[')).is_empty());
    let (tag, from) = read_intent(&press(&mut app, char('['))).expect("page 4..8");
    assert_eq!(from, 8);

    // Page 4..8 has no user prompt -> continues paging to 0..4 automatically.
    let (tag, from) = read_intent(&app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 4,
            records: tool_only_page(2, "c2"),
        }),
        0,
    ))
    .expect("page 0..4");
    assert_eq!(from, 4);

    // Page 0..4 contains the previous user prompt -> selects it and stops.
    let intents = app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 0,
            records: turn_page(1, "earlier prompt", "earlier reply"),
        }),
        0,
    );
    assert_eq!(read_intent(&intents), None);
    assert_eq!(selected(&mut app), ["earlier prompt"]);
}

/// Scrolling up prefetches an earlier page once within one screen of row 0,
/// before actually hitting row 0.
#[test]
fn scroll_up_prefetches_one_screen_before_row_zero() {
    let mut app = app();
    app.open();
    let (tag, from) = read_intent(&app.handle(head(8), 0)).expect("initial page");
    assert_eq!(from, 8);

    // A tall reply (~35 rows) so row 0 is more than one screen above the bottom.
    let tall: Vec<String> = (1..=35).map(|n| format!("line {n}")).collect();
    app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 4,
            records: turn_page(2, "prompt 2", &tall.join("\n")),
        }),
        0,
    );
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));

    // At the bottom (~35 rows, viewport ~16 rows), top > rows.
    // Scrolling up one line is still > 1 screen from row 0: no prefetch yet.
    assert_eq!(read_intent(&press(&mut app, control('y'))), None);

    // Scrolling up half a screen brings top within 1 screen of row 0 (but still > 0)
    // and triggers prefetch!
    let mut fetched = None;
    for _ in 0..3 {
        if let Some(req) = read_intent(&press(&mut app, control('u'))) {
            fetched = Some(req);
            break;
        }
    }
    let (_, from) = fetched.expect("prefetch triggered before row 0");
    assert_eq!(from, 4);
}

/// `g g` when `first == 0` issues no read; `[[` stops cleanly at `first == 0`
/// when no earlier prompt exists; empty/non-joining `Down::Page` stops paging.
#[test]
fn fetch_edge_cases_stop_cleanly_without_looping() {
    // 1. `g g` when `first == 0` already issues no `Up::Read`.
    let mut app = many_prompts();
    assert!(press(&mut app, char('g')).is_empty());
    assert_eq!(read_intent(&press(&mut app, char('g'))), None);
    assert_eq!(selected(&mut app), ["prompt 1"]);

    // 2. `[[` reaching `first == 0` with no earlier prompt stops cleanly.
    let mut app = super::app();
    app.open();
    let (tag, _) = read_intent(&app.handle(head(8), 0)).expect("initial page");
    app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 4,
            records: turn_page(2, "only prompt", "reply"),
        }),
        0,
    );
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "]]");
    assert_eq!(selected(&mut app), ["only prompt"]);

    assert!(press(&mut app, char('[')).is_empty());
    let (tag, from) = read_intent(&press(&mut app, char('['))).expect("page 0..4");
    assert_eq!(from, 4);

    let intents = app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 0,
            records: tool_only_page(1, "c1"),
        }),
        0,
    );
    assert_eq!(read_intent(&intents), None);

    // 3. Empty `Down::Page` stops `Fetch::First` instead of infinite-looping.
    let mut app = super::app();
    app.open();
    let (tag, _) = read_intent(&app.handle(head(12), 0)).expect("initial page");
    app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 8,
            records: turn_page(3, "prompt 3", "reply 3"),
        }),
        0,
    );
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));

    assert!(press(&mut app, char('g')).is_empty());
    let (tag, from) = read_intent(&press(&mut app, char('g'))).expect("page 4..8");
    assert_eq!(from, 8);

    let intents = app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 4,
            records: Vec::new(),
        }),
        0,
    );
    assert_eq!(read_intent(&intents), None);
}

/// Disconnect, session switch (A -> B -> A), and opening Search cancel an
/// in-flight `Fetch::First` cleanly.
#[test]
fn disconnect_session_switch_and_search_cancel_multi_page_fetch() {
    // 1. `Occurrence::Lost` cancels in-flight `Fetch::First`.
    let mut app = super::app();
    app.open();
    let (tag, _) = read_intent(&app.handle(head(12), 0)).expect("initial page");
    app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 8,
            records: turn_page(3, "prompt 3", "reply 3"),
        }),
        0,
    );
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));
    assert!(press(&mut app, char('g')).is_empty());
    let (tag, _) = read_intent(&press(&mut app, char('g'))).expect("page 4..8");

    app.handle(Occurrence::Lost(None), 10);
    let intents = app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 4,
            records: turn_page(2, "prompt 2", "reply 2"),
        }),
        20,
    );
    assert_eq!(read_intent(&intents), None);

    // 2. Session switch A -> B -> A cancels `Fetch::First` on A.
    let mut app = super::app();
    app.open();
    let (tag, _) = read_intent(&app.handle(head(16), 0)).expect("initial page");
    app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 12,
            records: turn_page(4, "prompt 4", "reply 4"),
        }),
        0,
    );
    sessions::known(
        &mut app,
        vec![sessions::brief("root", 4), sessions::brief("other", 1)],
        0,
    );
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));

    assert!(press(&mut app, char('g')).is_empty());
    let (tag, from) = read_intent(&press(&mut app, char('g'))).expect("page 8..12");
    assert_eq!(from, 12);

    // Switch root -> other -> root before page arrives.
    sessions::choose(&mut app, "other");
    sessions::choose(&mut app, "root");
    assert_eq!(app.session(), "root");

    // In-flight page arrives for root: does NOT continue fetching 4..8.
    let intents = app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 8,
            records: turn_page(3, "prompt 3", "reply 3"),
        }),
        0,
    );
    assert_eq!(read_intent(&intents), None);

    // 3. Opening Search during an in-flight `Fetch::First` hands paging to
    // Search without jumping the history cursor.
    let mut app = super::app();
    app.open();
    let (tag, _) = read_intent(&app.handle(head(16), 0)).expect("initial page");
    app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 12,
            records: turn_page(4, "prompt 4", "reply 4"),
        }),
        0,
    );
    text(&mut app);
    press(&mut app, Key::new(Code::Esc));

    assert!(press(&mut app, char('g')).is_empty());
    let (tag, _) = read_intent(&press(&mut app, char('g'))).expect("page 8..12");

    // Open search with `/`: `Fetch::First` is replaced by search's `Fetch::Page`.
    press(&mut app, char('/'));
    assert_eq!(app.focus(), Focus::Menu);

    // Page arrives: search continues reading back, and closing search does not
    // have `Fetch::First` active.
    let (next_tag, from) = read_intent(&app.handle(
        Occurrence::Down(Down::Page {
            tag,
            session: "root".into(),
            from: 8,
            records: turn_page(3, "prompt 3", "reply 3"),
        }),
        0,
    ))
    .expect("search reads next page");
    assert_eq!(from, 8);

    // Close search menu: `Down::Page` settles `Fetch::Page` and stops.
    press(&mut app, Key::new(Code::Esc));
    let intents = app.handle(
        Occurrence::Down(Down::Page {
            tag: next_tag,
            session: "root".into(),
            from: 4,
            records: turn_page(2, "prompt 2", "reply 2"),
        }),
        0,
    );
    assert_eq!(read_intent(&intents), None);
}
