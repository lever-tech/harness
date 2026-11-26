//! Terminal lines from the outline's already-scrolled screen.
use crate::outline::{Outline, Part};
use lh_front::{Line, line::Style};

/// Add the gutters, dim unfocused rows while focused, and pad to exactly height.
pub fn paint<K: Copy + Ord>(outline: &Outline<K, Line>, height: usize, focused: bool) -> Vec<Line> {
    let cursor = focused.then(|| outline.cursor()).flatten();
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
        let prefix = format!("{}{glyph}", " ".repeat(indent));
        let selected = row.key.is_some() && cursor == row.key && row.part != Part::Gap;
        let dimmed = cursor.is_some() && !selected && row.part != Part::Gap;

        let mut line = Line::new(Style::Chrome, &prefix);

        if let Some(content) = row.line() {
            line.paper = content.paper;
            line.spans.extend(content.spans.iter().cloned());
        }

        line.dim = dimmed;
        lines.push(line);
    }

    lines.resize_with(height, Line::default);
    lines
}
