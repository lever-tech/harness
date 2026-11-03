//! Styled runs, not per-cell strings. Only changed rows become ANSI; selection
//! geometry and copy text are computed from borrowed display clusters on demand.
use super::{palette::Drawn, state::Selection};
use lh_core::color::Color;
use lh_front::{
    grid::{CopyBreak, Fill, Frame},
    line::Style,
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
    fill: Ink,
}
#[derive(Debug)]
pub(crate) struct Canvas {
    width: usize,
    rows: Vec<Row>,
    cursor: Option<(usize, usize)>,
    selection: Option<((usize, usize), (usize, usize))>,
}
impl Canvas {
    pub(crate) fn frame(frame: Frame<'_>, colors: &Drawn, selection: Option<Selection>) -> Self {
        let width = usize::from(frame.size.width.max(1));
        let mut rows: Vec<Row> = frame
            .rows
            .into_iter()
            .map(|row| {
                let user = row.fill == Fill::User;
                let background = if user && colors.secondary != Color::Default {
                    colors.secondary
                } else {
                    colors.background
                };
                // Only a prompt and a badge fill their rows; elsewhere the
                // cells past the text keep the terminal's own background.
                let fill = match row.fill {
                    Fill::User => ink(Style::User, colors, background),
                    Fill::Badge => ink(Style::Badge, colors, background),
                    Fill::None => Ink::default(),
                };
                let mut text = String::new();
                let mut inks = Vec::new();
                for span in row.spans {
                    inks.push((text.len(), ink(span.style, colors, background)));
                    text.push_str(&span.text);
                }
                Row { text, inks, fill }
            })
            .collect();
        rows.resize_with(usize::from(frame.size.height), Row::default);
        Self {
            width,
            rows,
            cursor: frame
                .cursor
                .map(|c| (usize::from(c.column).min(width - 1), usize::from(c.row))),
            selection: selection.map(|s| s.ordered()),
        }
    }
    pub(crate) fn width(&self) -> usize {
        self.width
    }
    pub(crate) fn cursor(&self) -> Option<(usize, usize)> {
        self.cursor
    }
    fn selected_columns(&self, row: usize) -> Option<(usize, usize)> {
        let ((top, left), (bottom, right)) = self.selection?;
        (row >= top && row <= bottom).then_some((
            if row == top { left } else { 0 },
            if row == bottom {
                right.saturating_add(1)
            } else {
                self.width
            },
        ))
    }
    pub(crate) fn ansi(&self, previous: Option<&Self>) -> String {
        let previous =
            previous.filter(|old| old.width == self.width && old.rows.len() == self.rows.len());
        let mut out = String::new();
        for (index, row) in self.rows.iter().enumerate() {
            if previous.is_some_and(|old| {
                old.rows[index] == *row
                    && old.selected_columns(index) == self.selected_columns(index)
            }) {
                continue;
            }
            out.push_str(&format!("\x1b[{};1H", index + 1));
            let mut current = None;
            let mut used = 0;
            let mut offset = 0;
            let mut style = 0;
            for cluster in clusters(&row.text) {
                let cells = columns(cluster);
                if used + cells > self.width {
                    break;
                }
                while style + 1 < row.inks.len() && row.inks[style + 1].0 <= offset {
                    style += 1;
                }
                let mut ink = row.inks.get(style).map_or(row.fill, |(_, ink)| *ink);
                if self
                    .selected_columns(index)
                    .is_some_and(|(from, to)| used < to && used + cells.max(1) > from)
                {
                    ink.reverse = true;
                }
                if current != Some(ink) {
                    paint(&mut out, ink);
                    current = Some(ink);
                }
                out.push_str(cluster);
                used += cells;
                offset += cluster.len();
            }
            // Autowrap is off. Padding, including the vacated half of a wide
            // glyph, overwrites the previous row rather than leaving a ghost.
            while used < self.width {
                let mut ink = row.fill;
                if self
                    .selected_columns(index)
                    .is_some_and(|(a, b)| used >= a && used < b)
                {
                    ink.reverse = true;
                }
                if current != Some(ink) {
                    paint(&mut out, ink);
                    current = Some(ink);
                }
                out.push(' ');
                used += 1;
            }
            out.push_str("\x1b[0m");
        }
        out
    }
    pub(crate) fn selected(
        &self,
        selection: &Selection,
        breaks: &[Option<CopyBreak>],
    ) -> Option<String> {
        let ((top, left), (bottom, right)) = selection.ordered();
        let mut text = String::new();
        for index in top..=bottom.min(self.rows.len().saturating_sub(1)) {
            if index > top {
                match breaks.get(index).and_then(Option::as_ref) {
                    Some(join) => text.push_str(&join.gap),
                    None => text.push('\n'),
                }
            }
            let from = if index == top {
                left
            } else {
                breaks
                    .get(index)
                    .and_then(Option::as_ref)
                    .map_or(0, |join| join.indent)
            };
            let to = if index == bottom {
                right.saturating_add(1)
            } else {
                self.width
            };
            let mut used = 0;
            let mut line = String::new();
            for cluster in clusters(&self.rows[index].text) {
                let cells = columns(cluster);
                if used + cells > self.width {
                    break;
                }
                if used < to && used + cells.max(1) > from {
                    line.push_str(cluster);
                }
                used += cells;
            }
            text.push_str(line.trim_end_matches(' '));
        }
        let text = text.trim_end_matches('\n');
        (!text.trim().is_empty()).then(|| text.to_owned())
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
        // The accent behind the name, its text in the row's background.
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

#[cfg(test)]
mod tests {
    use super::*;
    use lh_front::{grid::Size, line::Line};
    fn canvas(rows: Vec<Line>, width: usize) -> Canvas {
        let (width, height) = (width as u16, rows.len() as u16);
        let frame = Frame::from_lines(Size { width, height }, rows, None);
        Canvas::frame(frame, &Drawn::default(), None)
    }
    fn frame(lines: &[&str], width: u16) -> Canvas {
        let lines = lines.iter().map(|s| Line::raw(Style::Plain, (*s).into()));
        canvas(lines.collect(), width.into())
    }
    /// What copying from cell `start` to cell `end` takes, rows joined by `breaks`.
    fn copied(
        canvas: &Canvas,
        start: (usize, usize),
        end: (usize, usize),
        breaks: &[Option<CopyBreak>],
    ) -> Option<String> {
        canvas.selected(&Selection { start, end }, breaks)
    }
    #[test]
    fn diff_changes_only_the_spinner_row_and_clears_wide_glyphs() {
        let before = frame(&["same", "中", "wait a"], 8);
        let after = frame(&["same", "x", "wait b"], 8);
        let ansi = after.ansi(Some(&before));
        assert!(!ansi.contains("\x1b[1;1H"));
        assert!(ansi.contains("\x1b[2;1H") && ansi.contains("\x1b[3;1H"));
        assert!(ansi.contains("x       "));
        assert!(after.ansi(Some(&after)).is_empty());
    }
    #[test]
    fn last_column_never_contains_half_a_wide_cluster() {
        assert!(!frame(&["a中"], 2).ansi(None).contains('中'));
        assert!(frame(&["♥\u{fe0f}"], 2).ansi(None).contains("♥\u{fe0f}"));
    }
    #[test]
    fn narrow_grid_joiner_chains_paint_and_copy_every_ordinary_letter() {
        use lh_front::{grid, line::Row, line::RowKind};
        let source = "a\u{200d}b\u{200d}c".repeat(64);
        let body = [Row::new(
            1,
            RowKind::Paragraph,
            Line::new(Style::Plain, &source),
        )];
        for width in 1..=8 {
            let rows = grid::rows(&body, width);
            let height = rows.len();
            assert!(rows.iter().all(|row| columns(&row.text()) <= width));
            let anchors: Vec<_> = (0..height).map(|index| Some((1, index))).collect();
            let breaks = grid::copy_breaks(&body, width, &anchors);
            let canvas = canvas(rows, width);
            let copied = copied(&canvas, (0, 0), (height - 1, width - 1), &breaks);
            assert_eq!(copied.as_deref(), Some(source.as_str()));
            let ansi = canvas.ansi(None);
            let counts = ["a\u{200d}", "b\u{200d}", "c"].map(|it| ansi.matches(it).count());
            assert_eq!(counts, [64; 3]);
        }
    }
    #[test]
    fn partial_cell_selection_keeps_each_supported_display_cluster_whole() {
        let atoms = "e\u{301}:1 ♥\u{fe0f}:2 👩🏽\u{200d}💻:2 👨\u{200d}👩\u{200d}👧\u{200d}👦:2 🇫🇷:2 각:2 لا:1 \
            ل\u{65f}\u{65e}أ:1 ꓹꓼ:1 ក\u{17d2}ក:1 ⵏ⵿ⴾ:1 א\u{200d}ל:1 \u{1a15}\u{1a17}\u{200d}\u{1a10}:1 \
            \u{10c32}\u{200d}\u{10c03}:1 \u{16d63}\u{16d67}\u{16d67}:1";
        for case in atoms.split(' ') {
            let (atom, width) = case.split_once(':').unwrap();
            let width: u16 = width.parse().unwrap();
            let column = usize::from(width) - 1;
            let canvas = frame(&[&format!("{atom}x")], width);
            let cell = copied(&canvas, (0, column), (0, column), &[None]);
            assert_eq!(cell.as_deref(), Some(atom));
            let ansi = canvas.ansi(None);
            assert!(ansi.contains(atom) && !ansi.contains('x'));
            let surrounded = format!("x{atom}y");
            let canvas = frame(&[&surrounded], width + 2);
            let inner = copied(&canvas, (0, 1), (0, column + 1), &[None]);
            assert_eq!(inner.as_deref(), Some(atom));
            let full = copied(&canvas, (0, 0), (0, column + 2), &[None]);
            assert_eq!(full.as_deref(), Some(surrounded.as_str()));
            assert!(canvas.ansi(None).contains(&surrounded));
        }
    }
    #[test]
    fn copy_keeps_combining_and_joiners_and_joins_only_soft_wraps() {
        let canvas = frame(&["e\u{301}👩\u{200d}💻", "next", "hard"], 8);
        let soft = Some(CopyBreak {
            gap: String::new(),
            indent: 0,
        });
        let copied = copied(&canvas, (0, 0), (2, 7), &[None, soft, None]);
        assert_eq!(copied.as_deref(), Some("e\u{301}👩\u{200d}💻next\nhard"));
    }
    #[test]
    fn copying_wrapped_words_restores_source_gaps_not_hanging_indent() {
        let canvas = frame(&["  first", "  second"], 8);
        let joined = Some(CopyBreak {
            gap: " ".into(),
            indent: 2,
        });
        let copied = copied(&canvas, (0, 0), (1, 7), &[None, joined]);
        assert_eq!(copied.as_deref(), Some("  first second"));
    }

    #[test]
    fn no_color_keeps_user_fill_and_accent_semantics() {
        let (mut colors, plain) = (Drawn::default(), Color::Default);
        let all = &mut colors;
        (all.foreground, all.background, all.secondary, all.accent) = (plain, plain, plain, plain);
        assert!(ink(Style::User, &colors, Color::Default).reverse);
        assert!(ink(Style::Accent, &colors, Color::Default).bold);
    }
}
