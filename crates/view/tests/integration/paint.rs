//! Painting never owns folds, scrolling or an extra cursor glyph.
use lh_front::{Line, line::Style};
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
    outline.lay(&blocks, &Words, 40, 30);
    outline.step(Step::Last);
    let screen = paint(&outline, 30, true);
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
    assert_eq!(screen[16].spans[0], (Style::Selection, "▸ ".into()));
    assert_eq!(screen[16].spans[1].0, Style::Selection);
    assert_eq!(screen[17].spans[1].0, Style::Selection);
    assert_eq!(screen[1].spans[1].0, Style::Code);
    assert!(
        screen[..16]
            .iter()
            .flat_map(|line| &line.spans)
            .all(|(style, _)| *style != Style::Selection)
    );
}

/// Height bounds apply to populated and empty screens, without changing the outline.
#[test]
fn exact_height() {
    let mut outline = Outline::<u8, Line>::default();
    assert_eq!(paint(&outline, 0, true).len(), 0);
    let empty = paint(&outline, 4, true);
    assert_eq!(empty.len(), 4);
    assert!(empty.iter().all(|line| line.text().is_empty()));

    outline.lay(&[block(1, 0, Shape::Plain)], &Words, 40, 4);
    assert_eq!(paint(&outline, 0, true).len(), 0);
    assert_eq!(paint(&outline, 1, true)[0].text(), "item 1");
    assert_eq!(outline.screen().len(), 2);
}

#[test]
fn a_focused_row_overrides_its_paper_until_focus_leaves() {
    let blocks = [block(1, 0, Shape::Plain)];
    let mut outline = Outline::default();
    outline.lay(&blocks, &Papered, 40, 4);

    // Without history focus the content keeps its own ground.
    let screen = paint(&outline, 4, true);
    assert_eq!(screen[0].paper, Some(Style::Paper));

    outline.step(Step::Last);
    assert_eq!(paint(&outline, 4, false)[0].paper, Some(Style::Paper));
    let screen = paint(&outline, 4, true);
    assert_eq!(screen[0].paper, Some(Style::Selection));
    assert!(
        screen[0]
            .spans
            .iter()
            .filter(|(_, text)| !text.is_empty())
            .all(|(style, _)| *style == Style::Selection)
    );
}
