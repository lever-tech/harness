//! Painting never owns folds, scrolling or a cursor glyph.
use lh_front::{
    Line,
    line::{Span, Style},
    width::columns,
};
use lh_view::outline::{Block, Content, Outline, Shape};
use lh_view::paint::paint;

struct Words;

impl Content<u8> for Words {
    type Line = Line;

    /// Give every block two head rows so continuation gutters are visible.
    fn head(&self, key: &u8, _: usize, _mover: bool) -> Vec<Line> {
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

    fn head(&self, _: &u8, _: usize, _mover: bool) -> Vec<Line> {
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
fn gutters() {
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
    outline.lay(&blocks, &Words, 40, 30);
    let screen = paint(&outline, 30, &[]);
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
            "  continued",
        ]
    );
    assert!(words[18..].iter().all(String::is_empty));
    assert_eq!(screen[16].spans[0], Span::of(Style::Chrome, "▸ "));
    assert_eq!(screen[16].spans[1].style, Style::Text);
    assert_eq!(screen[17].spans[0], Span::of(Style::Chrome, "  "));
    assert_eq!(screen[17].spans[1].style, Style::Code);
    assert_eq!(screen[1].spans[1].style, Style::Code);
    assert!(screen.iter().all(|line| !line.dim));
    assert!(
        screen
            .iter()
            .flat_map(|line| &line.spans)
            .all(|span| span.style != Style::Selection)
    );
}

/// Height bounds apply to populated and empty screens, without changing the outline.
#[test]
fn exact_height() {
    let mut outline = Outline::<u8, Line>::default();
    assert_eq!(paint(&outline, 0, &[]).len(), 0);
    let empty = paint(&outline, 4, &[]);
    assert_eq!(empty.len(), 4);
    assert!(empty.iter().all(|line| line.text().is_empty()));

    outline.lay(&[block(1, 0, Shape::Plain)], &Words, 40, 4);
    assert_eq!(paint(&outline, 0, &[]).len(), 0);
    assert_eq!(paint(&outline, 1, &[])[0].text(), "item 1");
    assert_eq!(outline.screen().len(), 2);
}

#[test]
fn a_papered_row_keeps_its_paper_and_position() {
    let blocks = [block(1, 0, Shape::Plain), block(2, 0, Shape::Plain)];
    let mut outline = Outline::default();
    outline.lay(&blocks, &Papered, 40, 4);

    let screen = paint(&outline, 4, &[]);
    assert_eq!(screen[0].paper, Some(Style::Paper));
    assert_eq!(screen[0].text(), "asked");
    assert_eq!(screen[2].paper, Some(Style::Paper));
    assert_eq!(screen[2].text(), "asked");
    assert!(screen.iter().all(|line| !line.dim));
}

struct Wrapped;

impl Content<u8> for Wrapped {
    type Line = Line;

    fn head(&self, _: &u8, width: usize, _mover: bool) -> Vec<Line> {
        Line::new(Style::Text, "abcdefghij")
            .wrap(width)
            .into_iter()
            .map(|line| line.clip(width))
            .collect()
    }

    fn body(&self, _: &u8, _: usize) -> Vec<Line> {
        Vec::new()
    }
}

#[test]
fn plain_rows_never_shift_or_rewrap_at_any_width() {
    let blocks = [block(1, 0, Shape::Plain), block(2, 0, Shape::Plain)];

    let mut outline = Outline::default();
    outline.lay(&blocks, &Wrapped, 10, 8);
    let before: Vec<_> = paint(&outline, 8, &[])
        .into_iter()
        .map(|line| line.text())
        .collect();

    outline.lay(&blocks, &Wrapped, 10, 8);
    let screen = paint(&outline, 8, &[]);
    let after: Vec<_> = screen.iter().map(Line::text).collect();

    assert_eq!(before, after);
    assert_eq!(screen[0].text(), "abcdefghij");
    assert_eq!(screen[2].text(), "abcdefghij");

    // Narrow widths (0, 1, 2): never exceed width or shift plain text.
    for width in [0usize, 1, 2] {
        let mut narrow = Outline::default();
        narrow.lay(&[block(1, 0, Shape::Plain)], &Wrapped, width, 12);

        let lines = paint(&narrow, 12, &[]);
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
            assert_eq!(lines[0].text(), "ab");
        }
    }
}

/// A block whose one row is its own source, so a mark can be read back.
struct Sourced;

impl Content<u8> for Sourced {
    type Line = Line;

    fn head(&self, _key: &u8, _width: usize, _mover: bool) -> Vec<Line> {
        vec![Line::new(Style::Text, "sourced").own(0)]
    }

    fn body(&self, _key: &u8, _width: usize) -> Vec<Line> {
        Vec::new()
    }
}

/// The spans of `line` that a mark covered, in the order they are drawn.
fn covered(line: &Line) -> Vec<&str> {
    line.spans
        .iter()
        .filter(|span| span.style == Style::Selection)
        .map(|span| span.text.as_str())
        .collect()
}

/// A mark counts its columns from the content, never from the left edge of
/// the screen: the gutter a deeper row stands behind is not selected.
#[test]
fn a_mark_is_content_relative_and_never_covers_the_gutter() {
    let blocks = [
        block(1, 0, Shape::Group { open: true }),
        block(2, 1, Shape::Plain),
    ];
    let mut outline = Outline::default();
    outline.lay(&blocks, &Sourced, 40, 6);

    let plain = paint(&outline, 6, &[]);
    let at = plain
        .iter()
        .position(|line| line.text().ends_with("sourced"))
        .expect("the deeper row is drawn");
    assert!(
        plain[at].text().len() > "sourced".len(),
        "the row stands behind a gutter: {:?}",
        plain[at].text()
    );

    let mut marks = vec![None; 6];
    marks[at] = Some(0..7);
    let painted = paint(&outline, 6, &marks);
    assert_eq!(
        painted[at].text(),
        plain[at].text(),
        "a mark rewrites nothing"
    );
    assert_eq!(covered(&painted[at]), ["sourced"], "the content only");

    marks[at] = Some(0..3);
    let painted = paint(&outline, 6, &marks);
    assert_eq!(covered(&painted[at]), ["sou"], "columns from the content");
    assert!(painted.iter().enumerate().all(|(row, line)| {
        row == at || line.spans.iter().all(|span| span.style != Style::Selection)
    }));
}
