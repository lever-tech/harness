//! Terminal lines from the outline's already-scrolled screen.
use crate::outline::{Glyph, Outline};
use lh_front::{Line, line::Style};
use std::ops::Range;

/// Add the gutters and pad to exactly height, with `marks` — one display
/// column range per screen row — on the selection ground.
///
/// A mark is content-relative, so it is applied before the gutter is put in
/// front of it: the width of the tree never shifts what a drag selected.
pub fn paint<K: Copy + Ord>(
    outline: &Outline<K, Line>,
    height: usize,
    marks: &[Option<Range<usize>>],
) -> Vec<Line> {
    let mut lines = Vec::with_capacity(height);

    for (index, row) in outline.screen().iter().take(height).enumerate() {
        let gutter = row.gutter();
        // A gutter too narrow for the mark keeps its column for the text.
        let glyph = match gutter < 2 {
            true => "",
            false => row.glyph.mark(),
        };
        let glyph_width = if glyph.is_empty() { 0 } else { 2 };
        let indent = gutter.saturating_sub(glyph_width);

        // The gutter is spaces and a mark: already escaped. Work still going
        // stands in the cell the block's mark comes back to, and keeps the
        // muted look its frame had at the end of a row; the tree's own marks
        // are chrome, and take their spaces with them.
        let mut line = match row.glyph {
            Glyph::Going(frame) if !glyph.is_empty() => {
                Line::raw(Style::Chrome, " ".repeat(indent)).and(Style::Muted, frame.to_owned())
            }
            _ => {
                let mut prefix = " ".repeat(indent);
                prefix.push_str(glyph);
                Line::raw(Style::Chrome, prefix)
            }
        };

        if let Some(content) = row.line() {
            let content = match marks.get(index).and_then(Option::as_ref) {
                Some(mark) => content.clone().selected(mark.start, mark.end),
                None => content.clone(),
            };
            line.paper = content.paper;
            line.spans.extend(content.spans);
        }

        lines.push(line);
    }

    lines.resize_with(height, Line::default);
    lines
}
