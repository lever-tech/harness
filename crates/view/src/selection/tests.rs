//! What a selection copies out of a hand-built layout: the tests below stand
//! in for a session, so what a drag reads is only the rows it crossed.
use super::*;
use crate::{
    outline::{Block, Content, Outline, Shape},
    page::Key,
};
use lh_front::{
    line::{Span, Style},
    source::{Place, RowSource},
};

/// The bodies of the blocks under test, by key: one screen row per line.
struct Bodies(BTreeMap<Key, Vec<Line>>);

impl Content<Key> for Bodies {
    type Line = Line;

    fn head(&self, _key: &Key, _width: usize, _mover: bool) -> Vec<Line> {
        Vec::new()
    }

    fn body(&self, key: &Key, _width: usize) -> Vec<Line> {
        self.0.get(key).cloned().unwrap_or_default()
    }
}

/// A key, so one test's blocks are told apart.
fn key(at: u64) -> Key {
    Key::Queued(at)
}

/// The layout of `blocks`, each an open leaf of the body rows given, tall
/// enough that every row of it is on screen.
fn laid(blocks: Vec<(Key, Vec<Line>)>) -> Outline<Key, Line> {
    let mut outline = Outline::default();
    let slate: Vec<Block<Key>> = blocks
        .iter()
        .enumerate()
        .map(|(at, (key, _))| Block {
            key: *key,
            depth: 0,
            shape: Shape::Leaf { open: true },
            stamp: u64::try_from(at).unwrap(),
        })
        .collect();
    let bodies = Bodies(blocks.into_iter().collect());
    outline.lay(&slate, &bodies, 40, 40);

    outline
}

/// One screen row that draws `text` from `bytes` of `row`.
fn drawn(style: Style, text: &str, row: &Arc<RowSource>, bytes: u32) -> Line {
    Line {
        spans: vec![Span::at(style, text, row, bytes)],
        ..Line::default()
    }
}

/// A body row of plain prose, its own source.
fn prose(index: u32, text: &str) -> Line {
    let row = Arc::new(RowSource::own(text).at(index));

    drawn(Style::Text, text, &row, 0)
}

/// A body row that draws nothing: a blank line inside a block.
fn blank(index: u32) -> Line {
    let row = Arc::new(RowSource::blank().at(index));

    drawn(Style::Text, "", &row, 0)
}

/// A body row that draws nothing and copies as `---`.
fn rule(index: u32) -> Line {
    let row = Arc::new(
        RowSource::own("")
            .at(index)
            .prefixed("---")
            .placed(Place::Rule),
    );

    drawn(Style::Text, "", &row, 0)
}

/// One row of a table: the padding either side of its cell is chrome, and
/// the cell is not.
fn cell_row(row: u32, col: u32, columns: u32, index: u32, text: &str) -> Line {
    let place = Place::Cell {
        row,
        col,
        columns,
        header: row == 0,
    };
    let source = Arc::new(RowSource::own(text).at(index).placed(place));

    Line {
        spans: vec![
            Span::of(Style::Muted, "  "),
            Span::at(Style::Text, text, &source, 0),
            Span::of(Style::Muted, "  "),
        ],
        ..Line::default()
    }
}

/// One end of a selection in a block's body: row `index`, byte `at`.
fn point(key: Key, index: u32, at: u32) -> Point {
    Point {
        band: Band::History {
            key,
            half: Half::Body,
        },
        index,
        at,
    }
}

/// The screen a test reads: the history alone, with nothing above or below it.
fn framed<'a>(outline: &'a Outline<Key, Line>, below: &'a Below) -> Frame<'a> {
    Frame {
        above: &[],
        outline,
        history: 40,
        below,
    }
}

/// The copy of a drag from `from` to `to`, as a person would read it.
fn copy(outline: &Outline<Key, Line>, from: Point, to: Point) -> Option<String> {
    let below = Below::default();

    match text(&framed(outline, &below), from, to) {
        Some(Copied::Text(text)) => Some(text),
        Some(Copied::TooLarge(bytes)) => panic!("{bytes} bytes is too large for this test"),
        None => None,
    }
}

#[test]
fn a_row_crossed_whole_copies_as_it_was_written() {
    let block = key(0);
    let outline = laid(vec![(block, vec![prose(0, "hello there")])]);

    assert_eq!(
        copy(&outline, point(block, 0, 0), point(block, 0, 11)).as_deref(),
        Some("hello there")
    );
}

#[test]
fn a_partial_row_copies_the_bytes_it_crossed() {
    let block = key(0);
    let outline = laid(vec![(block, vec![prose(0, "hello there")])]);

    assert_eq!(
        copy(&outline, point(block, 0, 6), point(block, 0, 11)).as_deref(),
        Some("there")
    );
}

#[test]
fn a_soft_wrap_rejoins_once_and_takes_its_bytes_in_order() {
    let block = key(0);
    let row = Arc::new(RowSource::own("one two three").at(0));
    let outline = laid(vec![(
        block,
        vec![
            drawn(Style::Text, "one two", &row, 0),
            drawn(Style::Text, " three", &row, 7),
        ],
    )]);

    // A drag from the first row to the last crosses the wrap once, so the
    // space the cut dropped comes back once.
    assert_eq!(
        copy(&outline, point(block, 0, 0), point(block, 0, 13)).as_deref(),
        Some("one two three")
    );
}

#[test]
fn a_selection_that_starts_in_one_row_and_ends_in_the_next_keeps_both() {
    let block = key(0);
    let outline = laid(vec![(
        block,
        vec![prose(0, "first row"), prose(1, "second row")],
    )]);

    assert_eq!(
        copy(&outline, point(block, 0, 6), point(block, 1, 6)).as_deref(),
        Some("row\nsecond")
    );
}

#[test]
fn the_gap_between_two_blocks_copies_one_blank_line() {
    let (first, second) = (key(0), key(1));
    let outline = laid(vec![
        (first, vec![prose(0, "one")]),
        (second, vec![prose(0, "two")]),
    ]);

    assert_eq!(
        copy(&outline, point(first, 0, 0), point(second, 0, 3)).as_deref(),
        Some("one\n\ntwo")
    );
}

#[test]
fn a_blank_row_inside_a_block_copies_a_paragraph_break() {
    let block = key(0);
    let outline = laid(vec![(
        block,
        vec![prose(0, "one"), blank(1), prose(2, "two")],
    )]);

    assert_eq!(
        copy(&outline, point(block, 0, 0), point(block, 2, 3)).as_deref(),
        Some("one\n\ntwo")
    );
}

#[test]
fn a_rule_copies_as_it_was_written() {
    let block = key(0);
    let outline = laid(vec![(
        block,
        vec![prose(0, "one"), rule(1), prose(2, "two")],
    )]);

    assert_eq!(
        copy(&outline, point(block, 0, 0), point(block, 2, 3)).as_deref(),
        Some("one\n---\ntwo")
    );
}

#[test]
fn a_key_that_left_the_layout_copies_nothing() {
    let block = key(0);
    let outline = laid(vec![(block, vec![prose(0, "one")])]);
    let gone = point(key(9), 0, 0);
    let below = Below::default();

    assert_eq!(copy(&outline, point(block, 0, 0), gone), None);
    assert_eq!(text(&framed(&outline, &below), gone, gone), None);
}

#[test]
fn a_row_the_selection_ended_on_marks_its_content_and_not_the_padding() {
    let block = key(0);
    let outline = laid(vec![(block, vec![cell_row(0, 0, 1, 0, "cell")])]);
    let below = Below::default();
    let marks = marks(
        &framed(&outline, &below),
        point(block, 0, 0),
        point(block, 0, 4),
    );

    // Two columns of padding are chrome: the mark begins after them.
    assert_eq!(marks[0], Some(2..6));
}

#[test]
fn a_row_outside_the_selection_is_not_marked() {
    let block = key(0);
    let outline = laid(vec![(block, vec![prose(0, "one"), prose(1, "two")])]);
    let below = Below::default();
    let marks = marks(
        &framed(&outline, &below),
        point(block, 0, 0),
        point(block, 0, 3),
    );

    assert_eq!(marks[0], Some(0..3));
    assert_eq!(marks[1], None);
}

#[test]
fn one_cell_copies_as_its_own_text_without_borders() {
    let block = key(0);
    let outline = laid(vec![(
        block,
        vec![
            cell_row(0, 0, 2, 0, "one"),
            cell_row(0, 1, 2, 1, "two"),
            cell_row(1, 0, 2, 2, "three"),
            cell_row(1, 1, 2, 3, "four"),
        ],
    )]);

    assert_eq!(
        copy(&outline, point(block, 3, 0), point(block, 3, 5)).as_deref(),
        Some("four")
    );
}

#[test]
fn a_row_of_cells_copies_as_a_table_row() {
    let block = key(0);
    let outline = laid(vec![(
        block,
        vec![
            cell_row(0, 0, 2, 0, "one"),
            cell_row(0, 1, 2, 1, "two"),
            cell_row(1, 0, 2, 2, "three"),
            cell_row(1, 1, 2, 3, "four"),
        ],
    )]);

    assert_eq!(
        copy(&outline, point(block, 0, 0), point(block, 1, 3)).as_deref(),
        Some("| one | two |")
    );
}

#[test]
fn two_rows_of_cells_copy_as_a_table_a_reader_can_paste() {
    let block = key(0);
    let outline = laid(vec![(
        block,
        vec![
            cell_row(0, 0, 2, 0, "one"),
            cell_row(0, 1, 2, 1, "two"),
            cell_row(1, 0, 2, 2, "three"),
            cell_row(1, 1, 2, 3, "four"),
        ],
    )]);

    assert_eq!(
        copy(&outline, point(block, 0, 0), point(block, 3, 4)).as_deref(),
        Some("| one | two |\n| --- | --- |\n| three | four |")
    );
}

#[test]
fn a_cell_that_holds_a_pipe_keeps_it_inside_its_own_cell() {
    let block = key(0);
    let outline = laid(vec![(
        block,
        vec![
            cell_row(0, 0, 2, 0, "one"),
            cell_row(0, 1, 2, 1, "a | b"),
            cell_row(1, 0, 2, 2, "three"),
            cell_row(1, 1, 2, 3, "four"),
        ],
    )]);

    assert_eq!(
        copy(&outline, point(block, 0, 0), point(block, 3, 4)).as_deref(),
        Some("| one | a \\| b |\n| --- | --- |\n| three | four |")
    );
}

#[test]
fn the_copy_is_bounded_and_says_how_large_the_selection_was() {
    let block = key(0);
    let long = "x".repeat(COPY_LIMIT + 32);
    let outline = laid(vec![(block, vec![prose(0, &long)])]);

    let below = Below::default();

    assert_eq!(
        text(
            &framed(&outline, &below),
            point(block, 0, 0),
            point(block, 0, long.len() as u32)
        ),
        Some(Copied::TooLarge(COPY_LIMIT + 32))
    );
}
