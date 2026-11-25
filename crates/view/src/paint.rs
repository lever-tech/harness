//! Terminal lines from the outline's already-scrolled screen.
use crate::outline::{Outline, Part};
use lh_front::{Line, line::Style};

/// Add the gutters, mark the block under the cursor subtly in its gutter, and pad to exactly height.
pub fn paint<K: Copy + Ord>(outline: &Outline<K, Line>, height: usize) -> Vec<Line> {
    let width = outline.width();
    let cursor = outline.focused().then(|| outline.cursor()).flatten();
    let mut lines = Vec::with_capacity(height);

    for row in outline.screen().iter().take(height) {
        let gutter = row.gutter();
        // A gutter too narrow for the mark keeps its column for the text.
        let glyph = match gutter < 2 {
            true => "",
            false => row.glyph.mark(),
        };
        let glyph_width = if glyph.is_empty() { 0 } else { 2 };
        let indent = gutter.saturating_sub(glyph_width);
        let selected = row.key.is_some() && cursor == row.key && row.part != Part::Gap;

        let mut line = if selected {
            selected_gutter(gutter, glyph, indent, width)
        } else {
            let prefix = format!("{}{glyph}", " ".repeat(indent));
            Line::new(Style::Chrome, &prefix)
        };

        if let Some(content) = row.line() {
            line.paper = content.paper;
            line.spans.extend(content.spans.iter().cloned());
        }

        if selected && gutter == 0 {
            line = line.clip(width);
        }

        lines.push(line);
    }

    lines.resize_with(height, Line::default);
    lines
}

/// Paint the left gutter of a selected row without exceeding the screen width.
fn selected_gutter(gutter: usize, glyph: &str, indent: usize, width: usize) -> Line {
    if gutter == 0 {
        return if width >= 2 {
            Line::new(Style::Heading, "▎")
        } else {
            Line::default()
        };
    }

    if gutter == 1 {
        return Line::new(Style::Heading, "▎");
    }

    if glyph.trim().is_empty() {
        return Line::new(Style::Heading, "▎").and(Style::Chrome, " ".repeat(gutter - 1));
    }

    if indent == 0 {
        return Line::new(Style::Heading, glyph);
    }

    let mut line = Line::new(Style::Heading, "▎");

    if indent > 1 {
        line = line.and(Style::Chrome, " ".repeat(indent - 1));
    }
    line.and(Style::Heading, glyph.to_owned())
}
