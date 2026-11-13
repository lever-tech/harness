//! Pure row-diff ANSI generation; ink mapping adapted from tui/canvas.rs.
use crate::palette::Drawn;
use lh_core::{
    color::Color,
    error::{Error, Result},
};
use lh_front::{
    Line,
    line::{Style, safe},
    width::{clusters, columns},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ink {
    foreground: Color,
    background: Color,
    bold: bool,
    italic: bool,
    reverse: bool,
}
impl Default for Ink {
    fn default() -> Self {
        Self {
            foreground: Color::Default,
            background: Color::Default,
            bold: false,
            italic: false,
            reverse: false,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Row {
    text: String,
    inks: Vec<(usize, Ink)>,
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
        colors: &Drawn,
    ) -> Result<Self> {
        let rows = (0..usize::from(size.1))
            .map(|index| {
                let mut row = Row::default();
                let mut left = (usize::from(size.0) * 16).min(16_384);
                if let Some(line) = lines.get(index) {
                    for (style, text) in &line.0 {
                        let prefix: String = text.chars().take(left).collect();
                        if prefix.len() < text.len() {
                            return Err(Error::new("TerminalLineLimit"));
                        }
                        left -= prefix.chars().count();
                        if prefix.is_empty() {
                            continue;
                        }
                        row.inks
                            .push((row.text.len(), ink(*style, colors, colors.background)));
                        row.text.push_str(&safe(&prefix));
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
            caret: caret.filter(|&(column, row)| column < size.0 && row < size.1),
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
            body.push_str(&format!("\x1b[{};1H", index + 1));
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
            // EL clears the old wide glyph's trailing half as well as ordinary cells.
            body.push_str("\x1b[0m\x1b[K");
        }
        if body.is_empty() && old.is_some_and(|old| old.caret == self.caret) {
            return Vec::new();
        }
        if let Some((column, row)) = self.caret {
            body.push_str(&format!("\x1b[{};{}H\x1b[?25h", row + 1, column + 1));
        }
        format!("\x1b[?2026h\x1b[?25l\x1b[?7l{body}\x1b[?7h\x1b[?2026l").into_bytes()
    }
}

fn ink(style: Style, colors: &Drawn, background: Color) -> Ink {
    let foreground = match style {
        Style::Secondary => colors.secondary,
        Style::Accent | Style::Link | Style::Code => colors.accent,
        _ => colors.foreground,
    };
    let mut ink = Ink {
        foreground,
        background,
        ..Default::default()
    };
    match style {
        Style::Name if colors.accent != Color::Default && background != Color::Default => {
            ink.foreground = background;
            ink.background = colors.accent;
        }
        Style::Name if colors.accent != Color::Default => {
            ink.foreground = colors.accent;
            ink.reverse = true;
        }
        Style::Name | Style::Accent | Style::Link if colors.accent == Color::Default => {
            ink.bold = true
        }
        Style::User if background == Color::Default => ink.reverse = true,
        Style::Badge if colors.secondary != Color::Default => ink.background = colors.secondary,
        Style::Badge => ink.reverse = true,
        Style::Bold => ink.bold = true,
        Style::Italic => ink.italic = true,
        Style::BoldItalic => {
            ink.bold = true;
            ink.italic = true;
        }
        _ => {}
    }
    ink
}
fn paint(out: &mut String, ink: Ink) {
    out.push_str("\x1b[0");
    for (color, channel) in [(ink.foreground, 38), (ink.background, 48)] {
        match color {
            Color::Default => {}
            Color::Index(n) => out.push_str(&format!(";{channel};5;{n}")),
            Color::Rgb(r, g, b) => out.push_str(&format!(";{channel};2;{r};{g};{b}")),
        }
    }
    if ink.bold {
        out.push_str(";1");
    }
    if ink.italic {
        out.push_str(";3");
    }
    out.push('m');
    if ink.reverse {
        out.push_str("\x1b[7m");
    }
}
