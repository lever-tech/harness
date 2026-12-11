//! One wrapping policy for painting, visual arrows and caret-following scroll.
use super::common::*;
use lh_front::{Line, width::columns};
use lh_view::composer::{Composer, Laid};

/// A complete layout snapshot, including the viewport-relative caret and scroll.
fn shown(laid: &Laid) -> (Vec<String>, Option<(u16, u16)>, usize, usize) {
    (
        laid.lines.iter().map(Line::text).collect(),
        laid.cursor,
        laid.scroll,
        laid.total_rows,
    )
}

/// The old prompt's word wrapping is retained, with long words cut only at whole clusters.
#[test]
fn snapshots_at_two_widths() {
    let mut editor = Composer::new();
    editor
        .set("one two three 世界 e\u{301} and averylongwordwithoutbreaks\nlast".into())
        .unwrap();
    assert_eq!(
        shown(&editor.lay(40, 10)),
        (
            vec![
                "one two three 世界 e\u{301} and".into(),
                "averylongwordwithoutbreaks".into(),
                "last".into()
            ],
            Some((2, 4)),
            0,
            3,
        )
    );
    assert_eq!(
        shown(&editor.lay(12, 10)),
        (
            vec![
                "one two".into(),
                "three 世界 e\u{301}".into(),
                "and".into(),
                "averylongwor".into(),
                "dwithoutbrea".into(),
                "ks".into(),
                "last".into()
            ],
            Some((6, 4)),
            0,
            7,
        )
    );
}

/// Visual arrows stay in the wrapped prompt, complete it, and only then reach recall.
#[test]
fn wrapped_arrows_before_recall() {
    let mut editor = Composer::new();
    editor.set("sent".into()).unwrap();
    editor.take();
    editor.set("abcdefghijklmno".into()).unwrap();
    editor.lay(12, 3);
    press(&mut editor, "up");
    assert_eq!(editor.text(), "abcdefghijklmno");
    assert_eq!(editor.lay(12, 3).cursor, Some((0, 3)));

    // The caret on the first row completes the draft before it looks back.
    press(&mut editor, "up");
    assert_eq!(editor.text(), "abcdefghijklmno");
    assert_eq!(editor.lay(12, 3).cursor, Some((0, 0)));

    press(&mut editor, "up");
    assert_eq!(editor.text(), "sent");
    press(&mut editor, "down");
    assert_eq!(editor.text(), "abcdefghijklmno");
    assert_eq!(editor.lay(12, 3).cursor, Some((1, 3)));
}

/// The preferred display column survives a shorter row and respects wide characters.
#[test]
fn preferred_column_and_wide_arrows() {
    let mut editor = at("世界abcd|\nx\n世界wxyz");
    editor.lay(12, 4);
    press(&mut editor, "down");
    assert_eq!(editor.lay(12, 4).cursor, Some((1, 1)));
    press(&mut editor, "down");
    assert_eq!(editor.lay(12, 4).cursor, Some((2, 8)));
    press(&mut editor, "up");
    assert_eq!(editor.lay(12, 4).cursor, Some((1, 1)));
    press(&mut editor, "up");
    assert_eq!(editor.lay(12, 4).cursor, Some((0, 8)));

    let mut editor = at("a|bc\n世界x");
    editor.lay(12, 3);
    press(&mut editor, "down");
    assert_eq!(editor.lay(12, 3).cursor, Some((1, 0)));
}

/// Scrolling follows the caret at either edge, including a caret after an exact-width word.
#[test]
fn cursor_scroll_and_wrap_seams() {
    let mut editor = Composer::new();
    editor.set("one\ntwo\nthree\nfour".into()).unwrap();
    assert_eq!(
        shown(&editor.lay(12, 2)),
        (vec!["three".into(), "four".into()], Some((1, 4)), 2, 4)
    );
    for _ in 0..3 {
        press(&mut editor, "up");
    }
    assert_eq!(
        shown(&editor.lay(12, 2)),
        (vec!["one".into(), "two".into()], Some((0, 3)), 0, 4)
    );

    editor.set("abcdefghijkl".into()).unwrap();
    assert_eq!(
        shown(&editor.lay(12, 2)),
        (vec!["abcdefghijkl".into(), "".into()], Some((1, 0)), 0, 2)
    );
    press(&mut editor, "up");
    assert_eq!(editor.lay(12, 2).cursor, Some((0, 0)));
    press(&mut editor, "down");
    assert_eq!(editor.lay(12, 2).cursor, Some((1, 0)));
}

/// Even one-cell/zero-sized windows keep whole source clusters and never paint over width.
#[test]
fn narrow_and_zero_geometry() {
    let mut editor = Composer::new();
    editor
        .set("世界e\u{301}👩\u{200d}💻\t\u{202e}".into())
        .unwrap();
    let original = editor.text().to_owned();
    for width in [40, 12, 2, 1, 0] {
        for rows in [0, 1, 3] {
            let laid = editor.lay(width, rows);
            assert!(laid.lines.len() <= usize::from(rows));
            assert!(
                laid.lines
                    .iter()
                    .all(|line| columns(&line.text()) <= usize::from(width))
            );
            if width == 0 || rows == 0 {
                assert_eq!(laid.cursor, None);
            } else {
                let (row, column) = laid.cursor.unwrap();
                assert!(row < rows);
                assert!(column < width);
            }
            assert_eq!(editor.text(), original);
        }
    }
}

/// Clicking places the caret at the clicked visual row and column, honoring wrapping,
/// wide clusters, and viewport scroll.
#[test]
fn click_places_caret_across_wrapped_wide_and_scrolled_rows() {
    let mut editor = Composer::new();
    editor.set("hello world\na中b\nthird".into()).unwrap();
    // Width 6 wraps: "hello", "world", "a中b", "third".
    editor.lay(6, 5);

    editor.click(0, 2);
    typing(&mut editor, "X");
    assert_eq!(editor.text(), "heXllo world\na中b\nthird");

    // Reset and test wide cluster (second cell of 中 stays before 中, never splits it).
    editor.set("hello world\na中b\nthird".into()).unwrap();
    editor.lay(6, 5);
    editor.click(2, 2);
    typing(&mut editor, "!");
    assert_eq!(editor.text(), "hello world\na!中b\nthird");

    // Clicking past the end of a row lands at its end; below the last row lands at text end.
    editor.set("hi\nbye".into()).unwrap();
    editor.lay(10, 4);
    editor.click(0, 9);
    typing(&mut editor, "!");
    assert_eq!(editor.text(), "hi!\nbye");
    editor.click(3, 0);
    typing(&mut editor, "?");
    assert_eq!(editor.text(), "hi!\nbye?");

    // Scrolled viewport maps viewport row 0 to the first visible row.
    editor.set("r0\nr1\nr2\nr3".into()).unwrap();
    let laid = editor.lay(10, 2);
    assert_eq!(laid.scroll, 2);
    editor.click(0, 1);
    typing(&mut editor, "X");
    assert_eq!(editor.text(), "r0\nr1\nrX2\nr3");
}
