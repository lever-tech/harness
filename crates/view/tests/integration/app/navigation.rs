//! Prompt motion is observed through the selected screen text.
use super::*;
use lh_front::line::Style;

/// Read the content the screen paints as selected, without inspecting the outline.
pub(super) fn selected(app: &mut App) -> Vec<String> {
    if app.focus() != Focus::History {
        return Vec::new();
    }
    let lines = app.screen(0).lines;
    let border = lines
        .iter()
        .rposition(|line| {
            line.spans
                .first()
                .is_some_and(|(style, text)| *style == Style::Chrome && text.starts_with('─'))
        })
        .unwrap_or(lines.len());

    lines[..border]
        .iter()
        .filter(|line| {
            !line.dim
                && !line
                    .spans
                    .first()
                    .is_some_and(|(style, _)| *style == Style::Notice)
        })
        .filter_map(|line| {
            let text = line.text();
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

#[test]
fn sticky_user_prompt_pins_last_scrolled_over_prompt_and_clicks_back_to_it() {
    use lh_front::keys::MouseKind;

    let mut app = following();
    let long_reply_1 = (1..=20)
        .map(|i| format!("first reply line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let long_reply_2 = (1..=20)
        .map(|i| format!("second reply line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let records = [
        started(1),
        user("first question\nsecond line of first"),
        answer(&long_reply_1),
        done(1),
    ];
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }

    // Scrolled at the bottom: `first question` is above the viewport, so its
    // first line sticks to row 0 with `Style::Paper`.
    let screen = app.screen(0);
    assert_eq!(screen.lines[0].text(), "first question");
    assert_eq!(screen.lines[0].paper, Some(Style::Paper));
    assert!(!screen.lines[0].dim);

    // Clicking the sticky row jumps directly back to `first question` in History,
    // and because `first question` is now at row 0 of history, it is not duplicated.
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column: 2,
            row: 0,
        },
        0,
    );
    assert_eq!(app.focus(), Focus::History);
    let jumped = app.screen(0);
    assert_eq!(jumped.lines[0].text(), "first question");
    assert_eq!(jumped.lines[1].text(), "second line of first");
    assert!(!jumped.lines[0].dim);
    assert!(!jumped.lines[1].dim);

    // Adding a second long turn and following the bottom updates the sticky row
    // to the second user message.
    let more = [
        started(2),
        user("second question"),
        answer(&long_reply_2),
        done(2),
    ];
    for (offset, record) in more.into_iter().enumerate() {
        app.handle(recorded(4 + offset as u64, record), 0);
    }
    kind(&mut app, "G");
    let screen = app.screen(0);
    assert_eq!(screen.lines[0].text(), "second question");
    assert_eq!(screen.lines[0].paper, Some(Style::Paper));
    assert!(screen.lines[0].dim);

    // A short conversation where the prompt is already visible has no sticky row.
    let mut short = following();
    for (seq, record) in [
        started(1),
        user("short prompt"),
        answer("short reply"),
        done(1),
    ]
    .into_iter()
    .enumerate()
    {
        short.handle(recorded(seq as u64, record), 0);
    }
    let lines: Vec<String> = short.screen(0).lines.iter().map(Line::text).collect();
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.contains("short prompt"))
            .count(),
        1,
        "{lines:?}"
    );
}

#[test]
fn sticky_prompt_edge_cases_multiline_follow_rewind_notice_and_resize() {
    use lh_front::line::Style;
    use lh_session::protocol::Down;

    // 1. Partially scrolled multiline prompt suppresses sticky until scrolled
    // past all of its rows; 1-row Ctrl+E / Ctrl+Y never stalls.
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 12).unwrap();
    app.open();
    app.handle(head(0), 0);
    let long_reply = (1..=16)
        .map(|i| format!("reply row {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    for (seq, record) in [
        started(1),
        user("prompt line one\nprompt line two\nprompt line three"),
        answer(&long_reply),
        done(1),
    ]
    .into_iter()
    .enumerate()
    {
        app.handle(recorded(seq as u64, record), 0);
    }

    // Lay out once, then jump to top so all three lines of the prompt are visible at rows 0..3.
    let _ = app.screen(0);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "gg");
    let at_top = app.screen(0);
    assert_eq!(at_top.lines[0].text(), "prompt line one");
    assert!(!at_top.lines[0].dim);

    // Scroll down 1 row: row 0 is now `prompt line two` (same user prompt), so
    // `prompt line one` must NOT stick above it.
    press(&mut app, control('e'));
    let scrolled_one = app.screen(0);
    assert_eq!(scrolled_one.lines[0].text(), "prompt line two");
    assert!(!scrolled_one.lines[0].dim);
    assert_ne!(scrolled_one.lines[0].text(), "prompt line one");

    // Scroll down past line two and line three (and gap): now sticky appears.
    for _ in 0..4 {
        press(&mut app, control('e'));
    }
    let past_prompt = app.screen(0);
    assert_eq!(past_prompt.lines[0].text(), "prompt line one");
    assert_eq!(past_prompt.lines[0].paper, Some(Style::Paper));

    // 2. Active notice banner sits above the sticky row without losing it.
    app.handle(
        Occurrence::Down(Down::Failed {
            tag: 99,
            error: lh_session::protocol::WireError {
                code: "Error".into(),
                summary: "temporary warning".into(),
                detail: None,
            },
        }),
        10,
    );
    let with_notice = app.screen(10);
    assert!(with_notice.lines[0].text().contains("temporary warning"));
    assert_eq!(with_notice.lines[1].text(), "prompt line one");

    // 3. Resizing down so history < 2 drops the sticky row cleanly without panic.
    app.handle(
        Occurrence::Resize {
            width: 60,
            height: 4,
        },
        10,
    );
    let tiny = app.screen(10);
    assert_eq!(tiny.lines.len(), 4);

    // 4. Scroll::Follow with a pre-existing cursor at row 0 must stay in Follow
    // mode when new turns arrive while Composer has focus.
    let mut follow_app =
        App::new("root".into(), ME.into(), origin(), Env::default(), 60, 12).unwrap();
    follow_app.open();
    follow_app.handle(head(0), 0);
    for (seq, record) in [
        started(1),
        user("turn one prompt"),
        answer("line a\nline b\nline c\nline d\nline e\nline f\nline g"),
        done(1),
    ]
    .into_iter()
    .enumerate()
    {
        follow_app.handle(recorded(seq as u64, record), 0);
    }
    // Select the answer block in History, then return to Composer and follow bottom.
    press(&mut follow_app, Key::new(Code::Esc));
    kind(&mut follow_app, "G");
    press(&mut follow_app, Key::new(Code::Char('i')));
    assert_eq!(follow_app.focus(), Focus::Composer);
    let _ = follow_app.screen(0);

    // Appending a second turn while following must auto-scroll to show its answer.
    for (offset, record) in [
        started(2),
        user("turn two prompt"),
        answer("latest line at bottom"),
        done(2),
    ]
    .into_iter()
    .enumerate()
    {
        follow_app.handle(recorded(4 + offset as u64, record), 0);
    }
    let bottom = text(&mut follow_app);
    assert!(
        bottom.contains("latest line at bottom"),
        "Scroll::Follow was broken by sticky probe: {bottom}"
    );

    // 5. Unfolded Kind::Rewind in Zoom::All never pins a rewound user prompt.
    let mut rewound = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 10).unwrap();
    rewound.open();
    rewound.handle(head(0), 0);
    let many_lines = (1..=14)
        .map(|i| format!("rewound reply {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    for (seq, record) in [
        started(1),
        user("abandoned prompt"),
        answer(&many_lines),
        done(1),
        serde_json::json!({ "type": "rewind", "to": 0 }),
    ]
    .into_iter()
    .enumerate()
    {
        rewound.handle(recorded(seq as u64, record), 0);
    }
    // Cycle zoom to Zoom::All so the rewind group unfolds.
    press(&mut rewound, Key::new(Code::Esc));
    kind(&mut rewound, "zz");
    let screen = rewound.screen(0);
    assert_ne!(
        screen.lines[0].text(),
        "abandoned prompt",
        "rewound prompt must not become sticky: {:?}",
        screen.lines.iter().map(Line::text).collect::<Vec<_>>()
    );
}

#[test]
fn sticky_prompt_sent_along_attached_click_below_notice_and_question_guard() {
    use lh_front::keys::MouseKind;
    use lh_front::line::Style;
    use lh_session::protocol::Down;

    // 1. User prompt with sent-along content (`own`) and attached file (`files`):
    // sticky stays suppressed while any row of that prompt is at top, then pins
    // its first line once scrolled past, and clicking at sticky_row > 0 (below a
    // notice banner) jumps back to the prompt.
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 12).unwrap();
    app.open();
    app.handle(head(0), 0);
    let prompt_text = "inspect attached file\n---\nsent along payload\nsecond payload line";
    let user_with_files = serde_json::json!({
        "type": "message",
        "message": {
            "role": "user",
            "content": prompt_text,
            "own": "inspect attached file".len(),
            "files": [{"type": "image/png", "bytes": 4096, "width": 800, "height": 600, "sha256": "a".repeat(64), "name": "shot.png"}]
        }
    });
    let long_reply = (1..=16)
        .map(|i| format!("analysis row {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    for (seq, record) in [started(1), user_with_files, answer(&long_reply), done(1)]
        .into_iter()
        .enumerate()
    {
        app.handle(recorded(seq as u64, record), 0);
    }

    let scrolled = app.screen(0);
    assert_eq!(scrolled.lines[0].text(), "inspect attached file");
    assert_eq!(scrolled.lines[0].paper, Some(Style::Paper));

    // Surface a notice banner so sticky moves to row 1 (`sticky_row > 0`).
    app.handle(
        Occurrence::Down(Down::Failed {
            tag: 1,
            error: lh_session::protocol::WireError {
                code: "Error".into(),
                summary: "banner above sticky".into(),
                detail: None,
            },
        }),
        10,
    );
    let with_notice = app.screen(10);
    assert!(with_notice.lines[0].text().contains("banner above sticky"));
    assert_eq!(with_notice.lines[1].text(), "inspect attached file");

    // Clicking the sticky row at y=1 jumps history back to the prompt.
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column: 2,
            row: 1,
        },
        10,
    );
    assert_eq!(app.focus(), Focus::History);
    let jumped = app.screen(10);
    assert!(
        jumped
            .lines
            .iter()
            .any(|line| line.text().contains("sent along")),
        "expected prompt with sent-along row on screen: {:?}",
        jumped.lines.iter().map(Line::text).collect::<Vec<_>>()
    );
    assert!(
        jumped
            .lines
            .iter()
            .any(|line| line.text().contains("attached")),
        "expected prompt with attached row on screen: {:?}",
        jumped.lines.iter().map(Line::text).collect::<Vec<_>>()
    );

    // Scroll back down to bottom, then surface an approval question: clicking
    // the sticky row during Focus::Question must be ignored.
    kind(&mut app, "G");
    press(&mut app, Key::new(Code::Char('i')));
    let before_q = app.screen(10);
    assert_eq!(before_q.lines[0].text(), "inspect attached file");

    ask(&mut app, "c1");
    assert_eq!(app.focus(), Focus::Question);
    let q_screen = app.screen(10);
    let sticky_y = q_screen
        .lines
        .iter()
        .position(|line| line.text() == "inspect attached file" && line.paper == Some(Style::Paper))
        .expect("sticky prompt should still be rendered above transcript during question");
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column: 2,
            row: sticky_y as u16,
        },
        10,
    );
    assert_eq!(app.focus(), Focus::Question);
}

#[test]
fn sticky_prompt_keeps_bottom_of_multiline_selected_block_visible() {
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 10).unwrap();
    app.open();
    app.handle(head(0), 0);
    let filler = (1..=8)
        .map(|i| format!("filler row {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    for (seq, record) in [
        started(1),
        user("pinned prompt"),
        answer(&filler),
        done(1),
        started(2),
        answer("selected top line\nselected bottom line"),
        done(2),
        started(3),
        answer("below line 1\nbelow line 2\nbelow line 3"),
        done(3),
    ]
    .into_iter()
    .enumerate()
    {
        app.handle(recorded(seq as u64, record), 0);
    }

    let _ = app.screen(0);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "gg");
    for _ in 0..8 {
        kind(&mut app, "j");
        let screen = app.screen(0);
        let texts: Vec<_> = screen.lines.iter().map(Line::text).collect();
        if texts.iter().any(|line| line.contains("selected top line")) {
            assert_eq!(texts[0], "pinned prompt");
            assert!(
                texts
                    .iter()
                    .any(|line| line.contains("selected bottom line")),
                "sticky prompt clipped bottom row of selected block: {texts:?}"
            );
            return;
        }
    }
    panic!("never landed on selected two-line answer");
}

#[test]
fn sticky_prompt_skips_leading_blank_lines() {
    use lh_front::line::Style;

    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 10).unwrap();
    app.open();
    app.handle(head(0), 0);
    let long_reply = (1..=14)
        .map(|i| format!("reply row {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    for (seq, record) in [
        started(1),
        user("\n   \nactual first line\nsecond line"),
        answer(&long_reply),
        done(1),
    ]
    .into_iter()
    .enumerate()
    {
        app.handle(recorded(seq as u64, record), 0);
    }

    let screen = app.screen(0);
    assert_eq!(screen.lines[0].text(), "actual first line");
    assert_eq!(screen.lines[0].paper, Some(Style::Paper));
}

#[test]
fn ctrl_y_scrolls_up_past_bottom_selected_block_under_sticky_prompt() {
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
        press(&mut app, Key::new(Code::Esc));
        let before = app.screen(0);
        assert_eq!(before.lines[0].text(), "top prompt");
        assert!(before.lines.iter().any(|line| line.text().contains("tail")));

        let mut previous: Vec<_> = before.lines.iter().map(Line::text).collect();
        for step in 0..3 {
            press(&mut app, control('y'));
            let after: Vec<_> = app.screen(0).lines.iter().map(Line::text).collect();
            assert_ne!(
                after, previous,
                "Ctrl+Y stalled at step {step} for `{bottom_text}`: {after:?}"
            );
            previous = after;
        }
    }
}

#[test]
fn sticky_prompt_appears_while_scrolling_unfolded_sent_along_user_body() {
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 10).unwrap();
    app.open();
    app.handle(head(0), 0);
    let head_text = "inspect attachment";
    let payload = (1..=14)
        .map(|i| format!("file line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let whole = format!("{head_text}\n\n{payload}");
    let attached = serde_json::json!({
        "type": "message",
        "input": 1,
        "message": {"role": "user", "content": whole, "own": head_text.len()},
    });
    for (seq, record) in [started(1), attached, done(1)].into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }

    // Unfold the sent-along user message and scroll down into its body rows.
    let _ = app.screen(0);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "gg");
    enter(&mut app);
    let _ = app.screen(0);
    for _ in 0..5 {
        press(&mut app, control('e'));
        let _ = app.screen(0);
    }

    let screen = app.screen(0);
    let texts: Vec<_> = screen.lines.iter().map(Line::text).collect();
    assert_eq!(
        texts[0], "inspect attachment",
        "prompt head should stick while scrolling sent-along body: {texts:?}"
    );
    assert!(
        texts[1..].iter().any(|line| line.contains("file line")),
        "expected attachment body rows below sticky header: {texts:?}"
    );
}

#[test]
fn sticky_prompt_does_not_pin_previous_prompt_on_next_prompts_leading_gap() {
    let mut app = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 10).unwrap();
    app.open();
    app.handle(head(0), 0);
    // History height is 8 (10 - 2 for border+draft).
    // Rows:
    // 0: first prompt
    // 1: gap
    // 2..=6: 5-line answer 1
    // 7: gap before second prompt
    // 8: second prompt
    // 9: gap
    // 10..=15: 6-line answer 2
    let reply1 = (1..=5)
        .map(|i| format!("first reply {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let reply2 = (1..=6)
        .map(|i| format!("second reply {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    for (seq, record) in [
        started(1),
        user("first prompt"),
        answer(&reply1),
        done(1),
        started(2),
        user("second prompt"),
        answer(&reply2),
        done(2),
    ]
    .into_iter()
    .enumerate()
    {
        app.handle(recorded(seq as u64, record), 0);
    }

    // Manual scroll landing on the gap row right before `second prompt` (row 9,
    // immediately after Turn 1's `▸ 0s · 00:00` summary row at row 8):
    // `first prompt` must not stick above `second prompt`.
    let _ = app.screen(0);
    press(&mut app, Key::new(Code::Esc));
    kind(&mut app, "gg");
    let _ = app.screen(0);
    for _ in 0..9 {
        press(&mut app, control('e'));
        let _ = app.screen(0);
    }
    let screen = app.screen(0);
    let texts: Vec<_> = screen.lines.iter().map(Line::text).collect();
    assert_eq!(
        texts[0], "",
        "top row should be Turn 2's leading gap: {texts:?}"
    );
    assert_eq!(
        texts[1], "second prompt",
        "Turn 2 prompt should follow gap: {texts:?}"
    );

    // Follow-mode boundary where `old_top` sits on Turn 1's last row (row 8)
    // and Turn 2's leading gap sits on row 9: probe shrinking by 1 must roll
    // back instead of pinning Turn 1 above Turn 2.
    let mut follow = App::new("root".into(), ME.into(), origin(), Env::default(), 60, 10).unwrap();
    follow.open();
    follow.handle(head(0), 0);
    // Rows 0..=8 (Turn 1 incl. summary), 9 (gap), 10 (second prompt), 11 (gap),
    // 12..=14 (3 reply lines) -> 15 rows + 1 tail = 16 -> top = 8.
    let short_reply2 = "s1\ns2\ns3";
    for (seq, record) in [
        started(1),
        user("first prompt"),
        answer(&reply1),
        done(1),
        started(2),
        user("second prompt"),
        answer(short_reply2),
    ]
    .into_iter()
    .enumerate()
    {
        follow.handle(recorded(seq as u64, record), 0);
    }
    let follow_texts: Vec<_> = follow.screen(0).lines.iter().map(Line::text).collect();
    assert_ne!(
        follow_texts[0], "first prompt",
        "follow-mode transition into Turn 2 must not pin Turn 1 above Turn 2: {follow_texts:?}"
    );
    assert!(
        follow_texts
            .iter()
            .any(|line| line.contains("second prompt")),
        "{follow_texts:?}"
    );
}
