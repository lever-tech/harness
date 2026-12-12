//! A drag over the history copies the text it crossed, as it was written.
//!
//! The pointer is driven the way a terminal reports it: a press, the drags
//! between, and a release on the surface's own clock. A click is the same
//! two occurrences in one place, and what it does waits for the release, so
//! nothing folds under a drag that begins on a head row.
use super::*;
use lh_front::{keys::MouseKind, line::Style, width::columns};
use lh_session::machine::{Delta, Live};

/// An app whose one answer is `markdown`, drawn at `width` by `height`.
fn said(markdown: &str, width: u16, height: u16) -> App {
    let mut app = App::new(
        "root".into(),
        ME.into(),
        origin(),
        Env::default(),
        width,
        height,
    )
    .unwrap();
    app.open();
    app.handle(head(0), 0);
    let records = [started(1), user("begin"), answer(markdown), done(1)];
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }

    app
}

/// The screen row and display column of the last line that holds `needle`:
/// what an answer says, rather than the prompt above it or the border below.
fn at(app: &mut App, needle: &str) -> (u16, u16) {
    let screen = app.screen(0);
    let found = screen
        .lines
        .iter()
        .enumerate()
        .filter_map(|(row, line)| {
            let text = line.text();
            let at = text.find(needle)?;

            Some((columns(&text[..at]), row))
        })
        .next_back()
        .unwrap_or_else(|| panic!("{needle:?} is not on the screen"));

    (
        u16::try_from(found.0).unwrap(),
        u16::try_from(found.1).unwrap(),
    )
}

/// Just past the last occurrence of `needle`.
fn after(app: &mut App, needle: &str) -> (u16, u16) {
    let (column, row) = at(app, needle);

    (column + u16::try_from(columns(needle)).unwrap(), row)
}

/// A whole drag, as a terminal reports it: down, across, up.
fn drag(app: &mut App, from: (u16, u16), to: (u16, u16), now: u64) -> Vec<Intent> {
    let press = down(app, from, now);
    let moved = moved(app, to, now);
    let up = up(app, to, now);

    asked(press.into_iter().chain(moved).chain(up).collect())
}

fn down(app: &mut App, at: (u16, u16), now: u64) -> Vec<Intent> {
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Press,
            column: at.0,
            row: at.1,
        },
        now,
    )
}

fn moved(app: &mut App, at: (u16, u16), now: u64) -> Vec<Intent> {
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Drag,
            column: at.0,
            row: at.1,
        },
        now,
    )
}

fn up(app: &mut App, at: (u16, u16), now: u64) -> Vec<Intent> {
    app.handle(
        Occurrence::Mouse {
            kind: MouseKind::Release,
            column: at.0,
            row: at.1,
        },
        now,
    )
}

/// The wheel, turned over `at`: what scrolls the history under a drag.
fn rolled(app: &mut App, kind: MouseKind, at: (u16, u16), now: u64) -> Vec<Intent> {
    app.handle(
        Occurrence::Mouse {
            kind,
            column: at.0,
            row: at.1,
        },
        now,
    )
}

/// A click: the button down and up in one place, on one clock.
fn click(app: &mut App, at: (u16, u16), now: u64) -> Vec<Intent> {
    super::click_at(app, at.0, at.1, now)
}

/// The one text the intents asked to copy.
fn copy_of(intents: Vec<Intent>) -> Option<String> {
    intents.into_iter().find_map(|intent| match intent {
        Intent::Copy(text) => Some(text),
        _ => None,
    })
}

/// The screen as a person sees it: what each row says, and the ground it
/// stands on, which is how a row pinned above the history reads.
fn shown(app: &mut App, now: u64) -> Vec<(String, Option<Style>)> {
    let screen = app.screen(now);

    screen
        .lines
        .iter()
        .map(|line| (line.text(), line.paper))
        .collect()
}

/// What a drag from `from` to `to` copies out of one answer.
fn copies(markdown: &str, from: &str, to: &str) -> String {
    let mut app = said(markdown, 60, 18);
    let start = at(&mut app, from);
    let end = after(&mut app, to);

    copy_of(drag(&mut app, start, end, 0)).expect("a copy")
}

/// What a drag across a table copies, at the width it is drawn at.
fn table_copies(markdown: &str, from: &str, to: &str, width: u16) -> String {
    let mut app = said(markdown, width, 18);
    let start = at(&mut app, from);
    let end = after(&mut app, to);

    copy_of(drag(&mut app, start, end, 0)).expect("a copy")
}

const TABLE: &str = "| A | B |\n| --- | --- |\n| a | b |\n| c | d |";

#[test]
fn a_wrapped_paragraph_copies_as_the_one_line_it_was() {
    let paragraph =
        "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron";

    assert_eq!(copies(paragraph, "alpha", "omicron"), paragraph);
}

#[test]
fn a_span_whose_edges_are_crossed_keeps_its_markers() {
    let markdown = "x **bold** and `code` y";

    assert_eq!(copies(markdown, "x ", "code"), "x **bold** and `code`");
}

#[test]
fn a_span_picked_from_inside_copies_what_it_shows() {
    let markdown = "x **bold** and `code` y";

    assert_eq!(copies(markdown, "bo", "ld"), "bold");
}

#[test]
fn paragraph_breaks_and_rules_are_kept_between_the_blocks() {
    assert_eq!(copies("one\n\ntwo", "one", "two"), "one\n\ntwo");
    assert_eq!(
        copies("first\n\n---\n\nsecond", "first", "second"),
        "first\n\n---\n\nsecond"
    );
}

#[test]
fn a_fence_around_the_selection_is_kept() {
    let markdown = "before\n\n```rs\nlet x = 1;\n\nlet y = 2;\n```\n\nafter";

    assert_eq!(
        copies(markdown, "before", "after"),
        "before\n\n```rs\nlet x = 1;\n\nlet y = 2;\n```\n\nafter"
    );
}

#[test]
fn one_cell_of_a_table_copies_its_text_without_a_pipe() {
    assert_eq!(table_copies(TABLE, "a", "a", 60), "a");
}

#[test]
fn one_row_of_a_table_copies_as_that_row() {
    assert_eq!(table_copies(TABLE, "a", "b", 60), "| a | b |");
}

#[test]
fn rows_of_a_table_copy_as_a_table_to_paste() {
    assert_eq!(
        table_copies(TABLE, "A", "d", 60),
        "| A | B |\n| --- | --- |\n| a | b |\n| c | d |"
    );
}

#[test]
fn a_column_of_a_table_keeps_the_columns_it_does_not_touch() {
    assert_eq!(
        table_copies(TABLE, "a", "c", 60),
        "| a | b |\n| --- | --- |\n| c |  |"
    );
}

#[test]
fn a_wrapped_cell_copies_as_one_cell_and_never_between_columns() {
    let table = "| A | B |\n| --- | --- |\n| one two three | x |";

    assert_eq!(
        table_copies(table, "one", "three", 16),
        "| one two three | x |"
    );
}

#[test]
fn a_table_a_drag_begins_before_and_ends_after_copies_as_a_table() {
    let markdown = format!("before\n\n{TABLE}\n\nafter");

    assert_eq!(
        table_copies(&markdown, "before", "after", 60),
        "before\n\n| A | B |\n| --- | --- |\n| a | b |\n| c | d |\n\nafter"
    );
}

#[test]
fn a_narrow_fallback_table_copies_as_the_table_it_is() {
    let narrow = 12;

    assert_eq!(table_copies(TABLE, "a", "a", narrow), "a");
    assert_eq!(table_copies(TABLE, "a", "b", narrow), "| a | b |");
    assert_eq!(
        table_copies(TABLE, "A", "d", narrow),
        "| A | B |\n| --- | --- |\n| a | b |\n| c | d |"
    );
}

#[test]
fn a_press_folds_nothing_and_its_release_folds_the_head_once() {
    let mut app = super::folding::worked();
    let call = at(&mut app, "shell");

    assert!(!text(&mut app).contains("ok"));
    down(&mut app, call, 0);
    assert!(!text(&mut app).contains("ok"), "a press folds nothing");

    up(&mut app, call, 0);
    assert!(text(&mut app).contains("ok"), "the click folds it");

    // Another click, past the window of a double, is another fold: one
    // press and one release fold a head once.
    let call = at(&mut app, "shell");
    click(&mut app, call, 1_000);
    assert!(
        !text(&mut app).contains("ok"),
        "the next click folds it back"
    );
}

/// A recorded call that asks the shell to run one command.
fn command(id: &str, argv: &str) -> serde_json::Value {
    let arguments = serde_json::json!({ "command": argv }).to_string();

    message(serde_json::json!({
        "role": "assistant",
        "tool_calls": [{
            "id": id,
            "type": "function",
            "function": { "name": "shell", "arguments": arguments },
        }],
    }))
}

#[test]
fn a_drag_from_a_head_row_selects_and_folds_nothing() {
    let mut app = following();
    let records = [
        started(1),
        user("begin"),
        command("a", "printf hello"),
        result("a"),
        done(1),
    ];
    for (seq, record) in records.into_iter().enumerate() {
        app.handle(recorded(seq as u64, record), 0);
    }
    assert!(!text(&mut app).contains("ok"), "the call starts folded");

    // The head row is a foldable block's, and the row that follows it in the
    // history is another block's: the drag crosses both.
    let call = at(&mut app, "printf hello");
    let below = (call.0, call.1 + 2);
    let intents = drag(&mut app, call, below, 0);

    assert!(!text(&mut app).contains("ok"), "a drag folds nothing");
    let copied = copy_of(intents).expect("the drag copied what it crossed");

    assert!(
        copied.contains("printf hello"),
        "the head row is part of the copy: {copied:?}"
    );
}

#[test]
fn the_composer_keeps_the_keys_through_every_gesture() {
    let mut app = said("alpha beta gamma", 60, 18);
    let word = at(&mut app, "beta");

    click(&mut app, word, 0);
    assert_eq!(app.focus(), Focus::Composer);

    let end = after(&mut app, "gamma");
    drag(&mut app, word, end, 2_000);
    assert_eq!(app.focus(), Focus::Composer);
}

#[test]
fn a_double_click_takes_the_word_and_a_triple_the_row() {
    let mut app = said("alpha beta gamma", 60, 18);
    let word = at(&mut app, "beta");

    // One click alone is no selection: it only arms the count.
    assert_eq!(copy_of(click(&mut app, word, 0)), None);
    assert_eq!(
        copy_of(click(&mut app, word, 400)).as_deref(),
        Some("beta"),
        "a second click within the window takes the word"
    );

    let mut app = said("alpha beta gamma", 60, 18);
    let word = at(&mut app, "beta");
    click(&mut app, word, 0);
    assert_eq!(
        copy_of(click(&mut app, word, 401)),
        None,
        "a click past the window is no double"
    );

    let mut app = said("alpha beta gamma", 60, 18);
    let word = at(&mut app, "beta");
    click(&mut app, word, 0);
    click(&mut app, word, 400);
    assert_eq!(
        copy_of(click(&mut app, word, 800)).as_deref(),
        Some("alpha beta gamma"),
        "a third click takes the whole row"
    );

    // A fourth begins again, and takes nothing of the row.
    assert_eq!(copy_of(click(&mut app, word, 1_200)), None);
}

#[test]
fn a_drag_at_the_bottom_edge_takes_one_row_at_a_time() {
    let long = (0..40)
        .map(|at| format!("line {at}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut app = said(&long, 60, 18);

    // A page back from the end, so a row that scrolls in is a row of text and
    // not the prompt the top of the history pins.
    let middle = at(&mut app, "line 34");
    rolled(&mut app, MouseKind::WheelUp, middle, 0);
    rolled(&mut app, MouseKind::WheelUp, middle, 0);

    let from = at(&mut app, "line 34");
    down(&mut app, from, 0);
    moved(&mut app, (2, 17), 0);
    assert_eq!(app.due(0), Some(60), "the edge drag asks when to go on");

    let before = shown(&mut app, 0);
    app.handle(Occurrence::Due, 60);
    let after = shown(&mut app, 60);
    assert_ne!(before, after, "one more row of the history came in");
    assert_eq!(app.due(60), Some(120), "and it asks again");

    app.handle(Occurrence::Due, 120);
    assert_eq!(app.due(120), Some(180), "one row at a time, and no more");

    let copied = copy_of(up(&mut app, (2, 17), 180)).expect("the drag copied what it crossed");
    assert!(copied.starts_with("line 34"), "{copied:?}");
    assert_ne!(app.due(180), Some(240), "a release ends the asking");
}

#[test]
fn an_edge_drag_at_the_end_of_the_history_stops_asking() {
    let mut app = said("alpha beta gamma", 60, 18);
    let first = at(&mut app, "alpha");

    down(&mut app, first, 0);
    moved(&mut app, (2, 17), 0);
    assert_eq!(app.due(0), Some(60));

    app.handle(Occurrence::Due, 60);
    assert_ne!(app.due(60), Some(120), "no row is left to come in");
}

#[test]
fn a_resize_under_the_button_ends_the_gesture_without_a_copy() {
    let mut app = said("alpha beta gamma", 60, 18);
    let start = at(&mut app, "alpha");
    let end = after(&mut app, "gamma");

    down(&mut app, start, 0);
    moved(&mut app, end, 0);
    app.handle(
        Occurrence::Resize {
            width: 40,
            height: 12,
        },
        0,
    );
    assert_eq!(
        copy_of(up(&mut app, end, 0)),
        None,
        "the rows the drag began on are gone"
    );
}

#[test]
fn a_delta_under_the_button_keeps_the_copy_the_drag_began_on() {
    let mut app = said("alpha beta gamma", 60, 18);
    let start = at(&mut app, "alpha");
    let end = after(&mut app, "gamma");

    down(&mut app, start, 0);
    moved(&mut app, end, 0);
    app.handle(
        event(Event::Live(Live::Delta(Delta::Text(
            "\n\nmore text".into(),
        )))),
        0,
    );

    assert_eq!(
        copy_of(up(&mut app, (start.0 + 5, end.1), 0)).as_deref(),
        Some("alpha beta gamma"),
        "the text it was anchored to is the text it took"
    );
}

#[test]
fn the_selection_shows_while_dragging_and_is_gone_after_the_release() {
    let mut app = said("alpha beta gamma", 60, 18);
    let start = at(&mut app, "alpha");
    let end = after(&mut app, "gamma");

    down(&mut app, start, 0);
    moved(&mut app, end, 0);

    let screen = app.screen(0);
    let line = screen
        .lines
        .iter()
        .find(|line| line.text().contains("alpha beta gamma"))
        .expect("the answer on screen");
    let marked: String = line
        .spans
        .iter()
        .filter(|span| span.style == Style::Selection)
        .map(|span| span.text.as_str())
        .collect();

    assert_eq!(marked, "alpha beta gamma", "the content is on the ground");
    assert_ne!(line.spans[0].style, Style::Selection, "no chrome is");

    let copied = copy_of(up(&mut app, end, 0)).expect("the release copies");
    assert_eq!(copied, "alpha beta gamma");
    assert!(
        text(&mut app).contains("copied 1 line"),
        "the person is told what they took"
    );
    let screen = app.screen(0);
    assert!(
        screen
            .lines
            .iter()
            .all(|line| line.spans.iter().all(|span| span.style != Style::Selection)),
        "no selection is left behind"
    );
}

#[test]
fn a_drag_across_a_table_copies_its_cells_and_never_a_rule() {
    let mut app = said(TABLE, 60, 18);
    let start = at(&mut app, "a");
    let end = after(&mut app, "d");

    let copied = copy_of(drag(&mut app, start, end, 0)).expect("a copy");
    let screen = app.screen(0);

    // The table is drawn with the rules between its cells, and those rules
    // are no part of what a drag copies: the cells are, as the table writes
    // them, and no column is ever taken between two of them.
    assert!(
        screen.lines.iter().any(|line| line.text().contains('┼')),
        "the table is drawn with the rule between its rows"
    );
    assert_eq!(copied, "| a | b |\n| --- | --- |\n| c | d |");
    assert!(!copied.contains(['─', '┼', '│']), "{copied:?}");
}

#[test]
fn a_selection_past_the_copy_limit_is_reported_and_not_copied() {
    let big = "x".repeat(120_000);
    let mut app = said(&big, 200, 18);
    let at_row = at(&mut app, "x");

    click(&mut app, at_row, 0);
    click(&mut app, at_row, 400);
    let intents = click(&mut app, at_row, 800);

    assert_eq!(copy_of(intents), None, "nothing that large is copied");
    assert!(
        text(&mut app).contains("too large to copy: 120000 bytes"),
        "{:?}",
        text(&mut app)
    );
}

#[test]
fn a_row_that_is_one_span_copies_the_text_it_shows() {
    // The row is the span exactly: reaching both its edges crosses neither,
    // so what a copy takes is what the row showed, and not its markers.
    assert_eq!(copies("`foo.rs`", "foo", "foo.rs"), "foo.rs");
    assert_eq!(copies("**bold**", "bold", "bold"), "bold");
}

#[test]
fn a_double_click_on_a_row_that_is_one_span_copies_what_it_shows() {
    let mut app = said("`foo.rs`", 60, 18);
    let dot = after(&mut app, "foo");

    click(&mut app, dot, 0);
    let copied = copy_of(click(&mut app, dot, 400)).expect("the second click copies");

    assert_eq!(copied, "foo.rs", "the word the click took, not its markers");
}

#[test]
fn a_row_with_words_around_its_span_keeps_the_markers_it_crosses() {
    assert_eq!(copies("x **bold**", "x", "bold"), "x **bold**");
}

#[test]
fn a_quote_row_with_no_words_is_kept_in_the_copy() {
    assert_eq!(
        copies("> alpha\n>\n> beta", "alpha", "beta"),
        "> alpha\n>\n> beta"
    );
}

#[test]
fn a_list_item_with_no_words_is_kept_in_the_copy() {
    // A marker with a space and nothing after it is an item with no words.
    assert_eq!(
        copies("- alpha\n- \n- beta", "alpha", "beta"),
        "- alpha\n-\n- beta"
    );
}

#[test]
fn a_heading_keeps_its_marker_when_the_selection_begins_at_its_start() {
    assert_eq!(copies("# Title\n\nbody", "#", "body"), "# Title\n\nbody");
}

#[test]
fn a_wrapped_list_item_keeps_its_marker_once() {
    let item = "- alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu";

    assert_eq!(copies(item, "-", "nu"), item);
}

#[test]
fn a_list_crossed_from_its_text_keeps_the_marker_of_its_rows() {
    assert_eq!(copies("- one\n- two", "one", "two"), "- one\n- two");
}

#[test]
fn a_row_taken_from_past_its_first_column_drops_its_marker() {
    assert_eq!(copies("- one", "ne", "one"), "ne");
}

#[test]
fn a_quote_keeps_its_marker_on_every_row_it_covers() {
    assert_eq!(
        copies("> quoted here\n\nafter", "quoted", "after"),
        "> quoted here\n\nafter"
    );
}

#[test]
fn a_link_crossed_whole_keeps_its_target() {
    assert_eq!(
        copies("see [docs](https://example.com) now", "see", "now"),
        "see [docs](https://example.com) now"
    );
}

#[test]
fn a_link_picked_from_inside_copies_what_it_shows() {
    assert_eq!(
        copies("see [docs](https://example.com) now", "do", "cs"),
        "docs"
    );
}

#[test]
fn another_session_on_screen_ends_the_drag_and_copies_nothing() {
    let mut app = said("alpha beta gamma", 60, 18);
    super::sessions::known(
        &mut app,
        vec![
            super::sessions::brief("root", 2),
            super::sessions::brief("other", 1),
        ],
        0,
    );

    let start = at(&mut app, "alpha");
    let end = after(&mut app, "gamma");
    down(&mut app, start, 0);
    moved(&mut app, end, 0);

    super::press(&mut app, key("ctrl+s"));
    for typed in "other".chars() {
        super::press(&mut app, char(typed));
    }
    super::press(&mut app, Key::new(Code::Enter));

    assert_eq!(
        app.due(0),
        None,
        "the gesture ended with the session it began in"
    );
    let intents = up(&mut app, (0, 2), 0);
    assert!(copy_of(intents).is_none(), "nothing is copied from it");
}

#[test]
fn a_window_that_loses_focus_ends_the_drag() {
    let mut app = said("alpha beta gamma", 60, 18);
    let start = at(&mut app, "alpha");
    let end = after(&mut app, "gamma");

    down(&mut app, start, 0);
    moved(&mut app, end, 0);
    app.handle(Occurrence::Focused(false), 0);

    assert_eq!(app.due(0), None, "no edge tick outlives the gesture");
    assert!(copy_of(up(&mut app, end, 0)).is_none(), "nothing is copied");
}

/// The screen row and display column of the one row that holds `needle`, and
/// nothing else on the screen does: what a draft row or the border says.
fn only(app: &mut App, needle: &str) -> (u16, u16) {
    let screen = app.screen(0);
    let found: Vec<(usize, usize)> = screen
        .lines
        .iter()
        .enumerate()
        .filter_map(|(row, line)| {
            let text = line.text();
            let at = text.find(needle)?;

            Some((columns(&text[..at]), row))
        })
        .collect();

    assert_eq!(found.len(), 1, "{needle:?} stands on one row");

    (
        u16::try_from(found[0].0).unwrap(),
        u16::try_from(found[0].1).unwrap(),
    )
}

#[test]
fn a_drag_over_the_border_copies_the_id_it_crossed() {
    let mut app = following();
    let start = only(&mut app, "root");
    let end = (start.0 + 4, start.1);

    assert_eq!(
        copy_of(drag(&mut app, start, end, 0)).as_deref(),
        Some("root"),
        "the id, and no rule or space of the border around it"
    );
}

#[test]
fn a_drag_across_the_border_copies_no_rule_it_crossed() {
    let mut app = following();
    let row = only(&mut app, "root").1;

    // From the frame at the left of the border to the fill at its right: the
    // drag crosses both, and neither is text of the border.
    let copied = copy_of(drag(&mut app, (0, row), (40, row), 0)).expect("a copy");

    assert_eq!(copied.trim_end(), "root", "the id, whole");
    assert!(!copied.contains('─'), "{copied:?}");
}

#[test]
fn a_drag_from_the_history_into_the_border_copies_both_in_order() {
    let mut app = said("alpha beta gamma", 60, 18);
    let start = at(&mut app, "alpha");
    let id = only(&mut app, "root");
    let copied = copy_of(drag(&mut app, start, (id.0 + 4, id.1), 0)).expect("a copy");

    assert!(copied.starts_with("alpha beta gamma\n"), "{copied:?}");
    assert!(copied.ends_with("root"), "{copied:?}");
    assert!(!copied.contains('─'), "{copied:?}");
}

#[test]
fn a_drag_over_a_wrapped_draft_copies_the_lines_as_they_were_typed() {
    // Narrow enough that the first line of the draft wraps, and two lines
    // under it.
    let mut app = said("alpha beta gamma", 22, 18);
    let typed = "one two three four five six\nsecond line";
    app.handle(Occurrence::Paste(typed.into()), 0);

    let start = only(&mut app, "one two");
    let end = after(&mut app, "line");
    assert_ne!(start.1, end.1, "the draft takes more than one screen row");

    assert_eq!(
        copy_of(drag(&mut app, start, end, 0)).as_deref(),
        Some(typed),
        "no break where the draft wrapped, and one where it was typed"
    );
}

#[test]
fn a_drag_over_the_draft_copies_its_blank_line() {
    let mut app = following();
    let typed = "first\n\nsecond";
    app.handle(Occurrence::Paste(typed.into()), 0);

    let start = only(&mut app, "first");
    let end = after(&mut app, "second");

    assert_eq!(
        copy_of(drag(&mut app, start, end, 0)).as_deref(),
        Some(typed)
    );
}

#[test]
fn a_click_in_the_draft_still_places_the_caret() {
    let mut app = following();
    kind(&mut app, "abc");
    let row = only(&mut app, "abc").1;

    click(&mut app, (1, row), 0);
    kind(&mut app, "X");

    assert!(text(&mut app).contains("aXbc"), "{:?}", text(&mut app));
}

#[test]
fn a_drag_over_a_line_of_the_draft_takes_no_prompt_marker_or_padding() {
    let mut app = following();
    app.handle(Occurrence::Paste("  indented twice".into()), 0);

    let start = only(&mut app, "indented twice");
    let end = after(&mut app, "twice");
    let copied = copy_of(drag(&mut app, start, end, 0)).expect("a copy");

    assert_eq!(copied, "indented twice", "the line, without its two spaces");
}

#[test]
fn a_drag_over_the_fault_above_the_history_copies_it() {
    let mut app = following();
    app.handle(
        event(Event::Fault(lh_session::protocol::WireError {
            code: "Error".into(),
            summary: "the provider answered with nothing".into(),
            detail: None,
        })),
        0,
    );

    let start = only(&mut app, "fault");
    let end = after(&mut app, "nothing");
    let copied = copy_of(drag(&mut app, start, end, 0)).expect("a copy");

    assert_eq!(
        copied, "fault · the provider answered with nothing",
        "the row as it stands, and nothing it does not say"
    );
}

#[test]
fn a_drag_from_the_fault_into_the_history_copies_both_in_order() {
    let mut app = said("alpha beta gamma", 60, 18);
    app.handle(
        event(Event::Fault(lh_session::protocol::WireError {
            code: "Error".into(),
            summary: "the provider answered with nothing".into(),
            detail: None,
        })),
        0,
    );

    let start = only(&mut app, "fault");
    let end = after(&mut app, "gamma");
    let copied = copy_of(drag(&mut app, start, end, 0)).expect("a copy");

    assert!(copied.starts_with("fault · the provider"), "{copied:?}");
    assert!(copied.ends_with("alpha beta gamma"), "{copied:?}");
}

#[test]
fn a_drag_from_the_draft_up_into_the_history_copies_both_in_order() {
    let mut app = said("alpha beta gamma", 60, 18);
    app.handle(Occurrence::Paste("draft words".into()), 0);

    let start = after(&mut app, "draft words");
    let end = at(&mut app, "alpha");
    let copied = copy_of(drag(&mut app, start, end, 0)).expect("a copy");

    assert!(copied.starts_with("alpha beta gamma"), "{copied:?}");
    assert!(copied.ends_with("draft words"), "{copied:?}");
    assert!(!copied.contains('─'), "{copied:?}");
}

#[test]
fn a_drag_over_the_draft_marks_it_while_the_button_is_down() {
    let mut app = following();
    kind(&mut app, "alpha beta");
    let start = only(&mut app, "alpha beta");
    let end = after(&mut app, "beta");

    down(&mut app, start, 0);
    moved(&mut app, end, 0);
    let screen = app.screen(0);
    let line = screen
        .lines
        .iter()
        .find(|line| line.text().contains("alpha beta"))
        .expect("the draft row");
    let marked: String = line
        .spans
        .iter()
        .filter(|span| span.style == Style::Selection)
        .map(|span| span.text.as_str())
        .collect();

    assert_eq!(marked, "alpha beta", "the draft's own text, on the ground");
    assert_eq!(copy_of(up(&mut app, end, 0)).as_deref(), Some("alpha beta"));
}

#[test]
fn a_drag_over_a_blank_line_of_the_draft_keeps_the_selection_in_the_draft() {
    let mut app = following();
    app.handle(Occurrence::Paste("first\n\nthird".into()), 0);

    let start = only(&mut app, "first");
    let blank = only(&mut app, "third").1 - 1;
    let end = after(&mut app, "third");

    down(&mut app, start, 0);
    moved(&mut app, (0, blank), 0);
    assert_ne!(
        app.due(0),
        Some(60),
        "the pointer is in the draft: no edge of the history asks for a row"
    );

    moved(&mut app, end, 0);
    assert_eq!(
        copy_of(up(&mut app, end, 0)).as_deref(),
        Some("first\n\nthird"),
        "the blank line the draft has is kept"
    );
}
