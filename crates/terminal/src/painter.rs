//! Pure row-diff ANSI generation: each span in the look its role has.
use lh_core::error::{Error, Result};
use lh_front::{
    Line,
    line::{Style, safe_borrowed},
    theme::{Color, Look, Theme},
    width::{clusters, columns},
};
use std::fmt::Write as _;

/// A look with nothing left open: what one run of cells is drawn in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Ink {
    foreground: Color,
    background: Color,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    reverse: bool,
}
impl From<Look> for Ink {
    fn from(look: Look) -> Self {
        Self {
            foreground: look.fg.unwrap_or_default(),
            background: look.bg.unwrap_or_default(),
            bold: look.bold,
            dim: look.dim,
            italic: look.italic,
            underline: look.underline,
            reverse: look.reverse,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Row {
    text: String,
    inks: Vec<(usize, Ink)>,
    /// The cells the row's spans leave over: its paper's background, or the
    /// text's where it names none.
    ground: Ink,
}

pub(crate) struct Frame {
    size: (u16, u16),
    rows: Vec<Row>,
    caret: Option<(u16, u16)>,
}

impl Frame {
    pub(crate) fn new(
        size: (u16, u16),
        lines: &[Line],
        caret: Option<(u16, u16)>,
        theme: &Theme,
    ) -> Result<Self> {
        let rows = (0..usize::from(size.1))
            .map(|index| {
                let line = lines.get(index);
                let paper = line.and_then(|line| line.paper);
                let dimmed = line.is_some_and(|line| line.dim);
                let mut ground: Ink = theme.look(paper.unwrap_or(Style::Text)).into();
                ground.dim |= dimmed;
                let mut row = Row {
                    ground,
                    ..Row::default()
                };
                let mut left = (usize::from(size.0) * 16).min(16_384);
                if let Some(line) = line {
                    for span in &line.spans {
                        let text = &span.text;
                        let count = text.chars().count();
                        if count > left {
                            return Err(Error::new("TerminalLineLimit"));
                        }
                        left -= count;
                        if text.is_empty() {
                            continue;
                        }
                        let mut ink: Ink = theme.ink(span.style, paper).into();
                        ink.dim |= dimmed;
                        row.inks.push((row.text.len(), ink));
                        // The shared escape policy is borrowed where the text
                        // needs no escaping, which is nearly every span.
                        row.text.push_str(&safe_borrowed(text));
                    }
                }
                let mut used = 0;
                let mut end = 0;
                for cluster in clusters(&row.text) {
                    let cells = columns(cluster);
                    if used + cells > usize::from(size.0) {
                        break;
                    }
                    used += cells;
                    end += cluster.len();
                }
                row.text.truncate(end);
                row.inks.retain(|(at, _)| *at < end);
                Ok(row)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            size,
            rows,
            caret: caret.filter(|&(row, column)| column < size.0 && row < size.1),
        })
    }

    /// An empty diff does not even toggle synchronized output or the cursor.
    pub(crate) fn diff(&self, old: Option<&Self>) -> Vec<u8> {
        let old = old.filter(|old| old.size == self.size);
        let mut body = String::new();
        for (index, row) in self.rows.iter().enumerate() {
            if old.is_some_and(|old| old.rows[index] == *row) {
                continue;
            }
            let _ = write!(body, "\x1b[{};1H", index + 1);
            let mut used = 0;
            let mut offset = 0;
            let mut style = 0;
            let mut current = None;
            for cluster in clusters(&row.text) {
                let cells = columns(cluster);
                if used + cells > usize::from(self.size.0) {
                    break;
                }
                while style + 1 < row.inks.len() && row.inks[style + 1].0 <= offset {
                    style += 1;
                }
                let ink = row.inks.get(style).map_or(Ink::default(), |(_, ink)| *ink);
                if current != Some(ink) {
                    paint(&mut body, ink);
                    current = Some(ink);
                }
                if used == 0 && cells == 0 {
                    body.push(' ');
                    used += 1;
                }
                body.push_str(cluster);
                used += cells;
                offset += cluster.len();
            }
            // EL clears the old wide glyph's trailing half as well as ordinary
            // cells, to the background set when it is sent. A row that fills
            // the width has nothing left to clear, and autowrap is off: the
            // cursor stands on its last cell, where EL would erase it.
            paint(&mut body, row.ground);
            if used < usize::from(self.size.0) {
                body.push_str("\x1b[K");
            }
        }
        if body.is_empty() && old.is_some_and(|old| old.caret == self.caret) {
            return Vec::new();
        }
        if let Some((row, column)) = self.caret {
            let _ = write!(body, "\x1b[{};{}H\x1b[?25h", row + 1, column + 1);
        }
        format!("\x1b[?2026h\x1b[?25l\x1b[?7l{body}\x1b[?7h\x1b[?2026l").into_bytes()
    }
}

fn paint(out: &mut String, ink: Ink) {
    out.push_str("\x1b[0");
    for (color, channel) in [(ink.foreground, 38), (ink.background, 48)] {
        match color {
            Color::Default => {}
            Color::Index(n) => {
                let _ = write!(out, ";{channel};5;{n}");
            }
            Color::Rgb(r, g, b) => {
                let _ = write!(out, ";{channel};2;{r};{g};{b}");
            }
        }
    }
    let attributes = [
        (ink.bold, ";1"),
        (ink.dim, ";2"),
        (ink.italic, ";3"),
        (ink.underline, ";4"),
        (ink.reverse, ";7"),
    ];
    for (_, code) in attributes.iter().filter(|(set, _)| *set) {
        out.push_str(code);
    }
    out.push('m');
}
