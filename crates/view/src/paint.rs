//! Terminal lines from the outline's already-scrolled screen.
use crate::outline::{Outline, Part};
use lh_front::{Line, line::Style};

/// Add the gutters, mark the block under the cursor as the selection, and pad to exactly height.
pub fn paint<K: Copy + Ord>(outline: &Outline<K, Line>, height: usize, focused: bool) -> Vec<Line> {
    let cursor = focused.then(|| outline.cursor()).flatten();
    let mut lines = Vec::with_capacity(height);

    for row in outline.screen().iter().take(height) {
        // A gutter too narrow for the mark keeps its column for the text.
        let glyph = match row.gutter() < 2 {
            true => "",
            false => row.glyph.mark(),
        };
        let glyph_width = if glyph.is_empty() { 0 } else { 2 };
        let indent = row.gutter().saturating_sub(glyph_width);
        let gutter = format!("{}{glyph}", " ".repeat(indent));
        let selected = row.key.is_some() && cursor == row.key && row.part != Part::Gap;
        let ink = if selected {
            Style::Selection
        } else {
            Style::Chrome
        };
        let mut line = Line::new(ink, &gutter);

        if let Some(content) = row.line() {
            line.paper = if selected {
                Some(Style::Selection)
            } else {
                content.paper
            };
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
