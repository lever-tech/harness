//! Painting never owns folds, scrolling or an extra cursor glyph.
use lh_front::{Line, line::Style, width::columns};
use lh_view::{
    outline::{Block, Content, Outline, Shape, Step},
    paint::paint,
};

struct Words;

impl Content<u8> for Words {
    type Line = Line;

    /// Give every block two head rows so continuation gutters are visible.
    fn head(&self, key: &u8, _: usize) -> Vec<Line> {
        vec![
            Line::new(Style::Text, &format!("item {key}")),
            Line::new(Style::Code, "continued"),
        ]
    }

    /// Open leaves expose one more continuation row.
    fn body(&self, _: &u8, _: usize) -> Vec<Line> {
        vec![Line::new(Style::Muted, "detail")]
    }
}

/// One block whose row stands on a ground of its own.
struct Papered;

impl Content<u8> for Papered {
    type Line = Line;

    fn head(&self, _: &u8, _: usize) -> Vec<Line> {
        vec![Line::new(Style::Prompt, "asked").on(Some(Style::Paper))]
    }

    fn body(&self, _: &u8, _: usize) -> Vec<Line> {
        Vec::new()
    }
}

/// Construct a small outline block without irrelevant revisions.
fn block(key: u8, depth: usize, shape: Shape) -> Block<u8> {
    Block {
        key,
        depth,
        shape,
        stamp: 0,
    }
}

/// All six visible gutter forms come from the outline, with depth counted once.
#[test]
fn gutters_and_cursor() {
    let blocks = [
        block(1, 0, Shape::Plain),
        block(2, 0, Shape::Leaf { open: true }),
        block(3, 0, Shape::Group { open: true }),
        block(4, 1, Shape::Plain),
        block(5, 1, Shape::Group { open: true }),
        block(6, 2, Shape::Plain),
        block(7, 0, Shape::Leaf { open: false }),
    ];
    let mut outline = Outline::default();
    outline.set_focused(true);
    outline.lay(&blocks, &Words, 40, 30);
    outline.step(Step::Last);
    let screen = paint(&outline, 30);
    let words: Vec<_> = screen.iter().map(Line::text).collect();

    assert_eq!(
        &words[..18],
        [
            "item 1",
            "continued",
            "",
            "▾ item 2",
            "│ continued",
            "│ detail",
            "",
            "▾ item 3",
            "│ continued",
            "  ├ item 4",
            "  │ continued",
            "  ▾ item 5",
            "  │ continued",
            "    └ item 6",
            "      continued",
            "",
            "▸ item 7",
            "▎ continued",
        ]
    );
    assert!(words[18..].iter().all(String::is_empty));
    assert_eq!(screen[16].spans[0], (Style::Heading, "▸ ".into()));
    assert_eq!(screen[16].spans[1].0, Style::Text);
    assert_eq!(screen[17].spans[0], (Style::Heading, "▎".into()));
    assert_eq!(screen[17].spans[2].0, Style::Code);
    assert_eq!(screen[1].spans[1].0, Style::Code);
    assert!(
        screen
            .iter()
            .flat_map(|line| &line.spans)
            .all(|(style, _)| *style != Style::Selection)
    );
}

/// Height bounds apply to populated and empty screens, without changing the outline.
#[test]
fn exact_height() {
    let mut outline = Outline::<u8, Line>::default();
    assert_eq!(paint(&outline, 0).len(), 0);
    let empty = paint(&outline, 4);
    assert_eq!(empty.len(), 4);
    assert!(empty.iter().all(|line| line.text().is_empty()));

    outline.lay(&[block(1, 0, Shape::Plain)], &Words, 40, 4);
    assert_eq!(paint(&outline, 0).len(), 0);
    assert_eq!(paint(&outline, 1)[0].text(), "item 1");
    assert_eq!(outline.screen().len(), 2);
}

#[test]
fn a_focused_row_keeps_its_paper_and_marks_the_gutter() {
    let blocks = [block(1, 0, Shape::Plain)];
    let mut outline = Outline::default();
    outline.lay(&blocks, &Papered, 40, 4);

    // Without a cursor the content keeps its own ground.
    outline.set_focused(true);
    let screen = paint(&outline, 4);
    assert_eq!(screen[0].paper, Some(Style::Paper));

    outline.step(Step::Last);
    outline.set_focused(false);
    assert_eq!(paint(&outline, 4)[0].paper, Some(Style::Paper));
    outline.set_focused(true);
    let screen = paint(&outline, 4);
    assert_eq!(screen[0].paper, Some(Style::Paper));
    assert_eq!(screen[0].spans[0], (Style::Heading, "▎".into()));
    assert_eq!(screen[0].spans[1], (Style::Prompt, "asked".into()));
}

struct Wrapped;

impl Content<u8> for Wrapped {
    type Line = Line;

    fn head(&self, _: &u8, width: usize) -> Vec<Line> {
        Line::new(Style::Text, "abcdefghij").wrap(width)
    }

    fn body(&self, _: &u8, _: usize) -> Vec<Line> {
        Vec::new()
    }
}

#[test]
fn selected_plain_rows_and_narrow_widths_never_exceed_layout_width() {
    let blocks = [block(1, 0, Shape::Plain), block(2, 0, Shape::Plain)];

    // Focused lay reserves 1 gutter column for a selected depth-0 plain block
    // so full-width text wraps cleanly without clipping or overflowing width.
    let mut outline = Outline::default();
    outline.set_focused(true);
    outline.lay(&blocks, &Wrapped, 10, 8);
    outline.step(Step::First);
    outline.lay(&blocks, &Wrapped, 10, 8);

    let screen = paint(&outline, 8);
    assert_eq!(screen[0].text(), "▎abcdefghi");
    assert_eq!(screen[1].text(), "▎j");
    assert_eq!(screen[2].text(), "");
    assert_eq!(screen[3].text(), "abcdefghij");
    for line in &screen {
        assert!(
            columns(&line.text()) <= 10,
            "row exceeded width 10: {:?}",
            line.text()
        );
    }

    // Even if paint is called focused without a preceding focused re-lay,
    // painted lines still stay within the layout width.
    let mut raw = Outline::default();
    raw.lay(&[block(1, 0, Shape::Plain)], &Wrapped, 10, 4);
    raw.step(Step::First);
    raw.set_focused(true);
    for line in paint(&raw, 4) {
        assert!(
            columns(&line.text()) <= 10,
            "raw painted row exceeded width 10: {:?}",
            line.text()
        );
    }

    // Narrow widths (0, 1, 2): never exceed width; width 1 keeps its column for text.
    for width in [0usize, 1, 2] {
        let mut narrow = Outline::default();
        narrow.set_focused(true);
        narrow.lay(&[block(1, 0, Shape::Plain)], &Wrapped, width, 12);
        narrow.step(Step::First);
        narrow.lay(&[block(1, 0, Shape::Plain)], &Wrapped, width, 12);

        let lines = paint(&narrow, 12);
        for line in &lines {
            assert!(
                columns(&line.text()) <= width,
                "width {width}: row {:?} exceeded width",
                line.text()
            );
        }
        if width == 0 {
            assert!(lines.iter().all(|line| line.text().is_empty()));
        } else if width == 1 {
            assert_eq!(lines[0].text(), "a");
        } else if width == 2 {
            assert_eq!(lines[0].text(), "▎a");
        }
    }
}
