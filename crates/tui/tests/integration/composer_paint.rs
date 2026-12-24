//! Composer border badges are spans, not parsed strings, and never displace the caret.
use lh_front::{Line, line::Style, width::columns};
use lh_tui::{
    composer::Composer,
    composer_paint::{Painted, bottom, paint},
};

/// Preserve all row boundaries when comparing a painted frame.
fn words(frame: &Painted) -> Vec<String> {
    frame.lines.iter().map(Line::text).collect()
}

/// Wide and narrow frame snapshots include the border, body, padding and cursor translation.
#[test]
fn snapshots_at_two_widths() {
    let left = Line::new(Style::Ask, "session name");
    let right = Line::new(Style::Notice, "14:32");
    let mut editor = Composer::new();
    editor.set("hello 世界\nnext".into()).unwrap();
    let wide = paint(&editor.lay(40, 3), 40, 3, &left, &right);
    assert_eq!(
        words(&wide),
        [
            "session name───────────────────────14:32",
            "hello 世界",
            "next",
            "",
        ]
    );
    assert_eq!(wide.cursor, Some((2, 4)));
    let narrow = paint(&editor.lay(12, 3), 12, 3, &left, &right);
    assert_eq!(words(&narrow), ["sessi…─14:32", "hello 世界", "next", ""]);
    assert_eq!(narrow.cursor, Some((2, 4)));
    assert_eq!(narrow.lines[0].spans[0].style, Style::Ask);
    assert_eq!(narrow.lines[0].spans[0].text, "sessi");
    assert_eq!(narrow.lines[0].spans.last().unwrap().style, Style::Notice);
    assert_eq!(narrow.lines[0].spans.last().unwrap().text, "14:32");
}

/// The border clips left first, retains whole wide/combining clusters and favors the right badge.
#[test]
fn badge_priority_and_clusters() {
    let mut editor = Composer::new();
    let left = Line::new(Style::Strong, "世界e\u{301} abc");
    let right = Line::new(Style::Ask, "R");
    let frame = paint(&editor.lay(7, 1), 7, 1, &left, &right);
    assert_eq!(words(&frame), ["世界…─R", ""]);
    assert_eq!(frame.cursor, Some((1, 0)));

    let frame = paint(
        &editor.lay(2, 1),
        2,
        1,
        &left,
        &Line::new(Style::Notice, "right"),
    );
    assert_eq!(frame.lines[0].text(), "ri");

    // A badge cut down to no letter gives its place to the rule.
    let frame = paint(&editor.lay(1, 1), 1, 1, &left, &Line::default());
    assert_eq!(frame.lines[0].text(), "─");
}

/// The draft's place at the bottom of a screen: what it needs, up to a
/// third of the rows there are, and always under its border.
#[test]
fn the_bottom_takes_a_third_of_the_screen_at_most() {
    let empty = Line::default();
    let mut editor = Composer::new();

    // An empty draft is one row under its border.
    let frame = bottom(&mut editor, 20, 9, &empty, &empty, None);
    assert_eq!(words(&frame), ["────────────────────", ""]);
    assert_eq!(frame.cursor, Some((1, 0)));

    // What it needs, while that is under a third of nine rows.
    editor.set("one\ntwo".into()).unwrap();
    let frame = bottom(&mut editor, 20, 9, &empty, &empty, None);
    assert_eq!(words(&frame), ["────────────────────", "one", "two"]);

    // A third of six rows is two: the rest of the draft scrolls, and the
    // caret comes with it. What stays out of sight above is counted.
    editor.set("one\ntwo\nthree\nfour\nfive".into()).unwrap();
    let frame = bottom(&mut editor, 20, 6, &empty, &empty, None);
    assert_eq!(words(&frame), ["─────────↑3─────────", "four", "five"]);
    assert_eq!(frame.cursor, Some((2, 4)));
}

/// A tall draft counts the rows it hides above and below, the count follows
/// a scroll by itself, and it goes when every row fits.
#[test]
fn a_clipped_draft_counts_what_it_hides_and_what_fits_says_nothing() {
    let empty = Line::default();
    let mut editor = Composer::new();
    editor.set("one\ntwo\nthree\nfour\nfive".into()).unwrap();

    // The caret is at the end: three rows stand above what shows.
    let frame = bottom(&mut editor, 20, 6, &empty, &empty, None);
    assert_eq!(words(&frame), ["─────────↑3─────────", "four", "five"]);

    // One row back, and the row below is counted too.
    assert!(editor.scroll(false));
    let frame = bottom(&mut editor, 20, 6, &empty, &empty, None);
    assert_eq!(words(&frame), ["───────↑2 ↓1────────", "three", "four"]);

    // The caret stays where it was: the window moved, not the draft.
    assert_eq!(frame.cursor, None);

    // Two rows back, the whole draft is below.
    assert!(editor.scroll(false));
    let frame = bottom(&mut editor, 20, 6, &empty, &empty, None);
    assert_eq!(words(&frame), ["───────↑1 ↓2────────", "two", "three"]);
    assert!(editor.scroll(false));
    let frame = bottom(&mut editor, 20, 6, &empty, &empty, None);
    assert_eq!(words(&frame), ["─────────↓3─────────", "one", "two"]);

    // What fits whole has nothing to count.
    editor.set("one\ntwo".into()).unwrap();
    let frame = bottom(&mut editor, 20, 6, &empty, &empty, None);
    assert_eq!(words(&frame), ["────────────────────", "one", "two"]);
}

/// Empty badges are a plain border; zero rows or zero columns have no drawable caret.
#[test]
fn empty_and_zero_geometry() {
    let mut editor = Composer::new();
    let empty = Line::default();
    for (width, rows, expected, cursor) in [
        (4, 2, vec!["────", "", ""], Some((1, 0))),
        (4, 0, vec!["─↓1─"], None),
        (0, 2, vec!["", "", ""], None),
        (0, 0, vec![""], None),
    ] {
        let frame = paint(&editor.lay(width, rows), width, rows, &empty, &empty);
        assert_eq!(words(&frame), expected);
        assert_eq!(frame.cursor, cursor);
    }
}

/// The scrolled viewport's cursor is offset by exactly the border, not the hidden source rows.
#[test]
fn scrolled_cursor_and_width_bounds() {
    let mut editor = Composer::new();
    editor.set("one\ntwo\nthree\nfour".into()).unwrap();
    let left = Line::new(Style::Ask, "👩\u{200d}💻 session");
    let right = Line::new(Style::Muted, "世界");
    let laid = editor.lay(12, 2);
    assert_eq!(laid.scroll, 2);
    let frame = paint(&laid, 12, 2, &left, &right);
    assert_eq!(frame.cursor, Some((2, 4)));
    assert_eq!(&words(&frame)[1..], ["three", "four"]);

    for width in 0..=40 {
        let frame = paint(&editor.lay(width, 2), width, 2, &left, &right);
        assert_eq!(frame.lines.len(), 3);
        assert!(
            frame
                .lines
                .iter()
                .all(|line| columns(&line.text()) <= usize::from(width))
        );
        if let Some((row, column)) = frame.cursor {
            assert!((1..=2).contains(&row));
            assert!(column < width);
        }
    }
}
