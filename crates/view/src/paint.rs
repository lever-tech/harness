//! Terminal lines from the outline's already-scrolled screen.
use crate::outline::{Glyph, Outline, Part};
use lh_front::{Line, line::Style};

/// Add the gutters, mark the block under the cursor as the selection, and pad to exactly height.
pub fn paint<K: Copy + Ord>(outline: &Outline<K, Line>, height: usize) -> Vec<Line> {
    let cursor = outline.cursor();
    let mut lines = Vec::with_capacity(height);

    for row in outline.screen().iter().take(height) {
        let glyph = match row.glyph {
            Glyph::None => "",
            Glyph::Closed => "▸ ",
            Glyph::Open => "▾ ",
            Glyph::Branch => "├ ",
            Glyph::Last => "└ ",
            Glyph::Rail => "│ ",
            Glyph::Blank => "  ",
        };
        let glyph_width = if glyph.is_empty() { 0 } else { 2 };
        let indent = row.gutter().saturating_sub(glyph_width);
        let gutter = format!("{}{glyph}", " ".repeat(indent));
        let mut line = Line::new(Style::Chrome, &gutter);

        if let Some(content) = row.line() {
            let selected = cursor == Some(row.key) && row.part != Part::Gap;
            line.paper = content.paper;
            line.spans.extend(content.spans.iter().map(|(style, text)| {
                let style = if selected { Style::Selection } else { *style };
                (style, text.clone())
            }));
        }

        lines.push(line);
    }

    lines.resize_with(height, Line::default);
    lines
}
