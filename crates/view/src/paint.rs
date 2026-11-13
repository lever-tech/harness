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
            line.0.extend(content.0.iter().map(|(style, text)| {
                let style = if selected { Style::Selection } else { *style };
                (style, text.clone())
            }));
        }

        lines.push(line);
    }

    lines.resize_with(height, || Line(Vec::new()));
    lines
}

/// Independently painted history and always-visible live facts.
/// Build after an outline layout or owner update; timer ticks replace only status lines.
pub struct Frame {
    history: Vec<Line>,
    status: Vec<Line>,
    live: crate::page::lines::live::Live,
    width: usize,
}

impl Frame {
    /// Paint an already-laid-out history viewport and capture its independent live surface.
    pub fn new<K: Copy + Ord>(
        outline: &Outline<K, Line>,
        live: crate::page::lines::live::Live,
        now_ms: u64,
        width: usize,
        history_height: usize,
    ) -> Self {
        let status = live.lines(now_ms, width);

        Self {
            history: paint(outline, history_height),
            status,
            live,
            width,
        }
    }

    /// Advance animation and timers without touching history layout or painted history lines.
    pub fn tick(&mut self, now_ms: u64) {
        self.status = self.live.lines(now_ms, self.width);
    }

    /// The cached history viewport, unchanged by time-only repaints.
    pub fn history(&self) -> &[Line] {
        &self.history
    }

    /// Uncollapsed status, consent and faults, outside the history viewport's scrolling.
    pub fn status(&self) -> &[Line] {
        &self.status
    }
}
