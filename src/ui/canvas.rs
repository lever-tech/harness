//! The frame's cells and the ANSI a terminal reads: every row written each
//! frame, so nothing depends on what the last frame left where.
#[cfg(test)]
use super::line::Line;
use super::{line::Style, palette::Drawn};
use lh_core::color::Color;
use lh_front::width::char_columns;

/// How one cell is painted. `Color::Default` is the terminal's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Ink {
    pub foreground: Color,
    pub background: Color,
    pub bold: bool,
    pub italic: bool,
    pub reverse: bool,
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

#[derive(Clone, Debug)]
struct Cell {
    /// The cell's text: a character, or a character with its combining marks.
    text: String,
    ink: Ink,
    /// The empty half of a cell wider than one column.
    wide: bool,
}

/// A frame of fixed width and height. The terminal paints it; tests read it.
pub(super) struct Canvas {
    width: usize,
    height: usize,
    cells: Vec<Cell>,
    cursor: Option<(usize, usize)>,
}

impl Canvas {
    pub(super) fn new(width: usize, height: usize) -> Self {
        let blank = Cell {
            text: " ".into(),
            ink: Ink::default(),
            wide: false,
        };
        Self {
            width,
            height,
            cells: vec![blank; width * height],
            cursor: None,
        }
    }

    pub(super) fn set_cursor(&mut self, column: usize, row: usize) {
        if column <= self.width && row < self.height {
            self.cursor = Some((column, row));
        }
    }

    pub(super) fn cursor(&self) -> Option<(usize, usize)> {
        self.cursor
    }

    /// Paint one semantic row at `row`, clipped to the frame. The line's own
    /// wrapping has already happened; this is only the cell mapping.
    #[cfg(test)]
    pub(super) fn line(&mut self, row: usize, line: &Line, colors: &Drawn) {
        if row >= self.height {
            return;
        }
        let user = line.0.iter().any(|(style, _)| *style == Style::User);
        let background = if user && colors.secondary != Color::Default {
            colors.secondary
        } else {
            colors.background
        };
        let mut column = 0;
        for (style, text) in &line.0 {
            let ink = ink(*style, colors, background);
            for ch in text.chars() {
                let width = char_columns(ch);
                if width == 0 {
                    if column > 0 {
                        self.append(column - 1, row, ch);
                    }
                    continue;
                }
                if column >= self.width {
                    break;
                }
                self.put(column, row, ch, width, ink);
                column += width;
            }
            if column >= self.width {
                break;
            }
        }
        // The user's message is a rectangle: fill the rest of the row with
        // its background, never a ragged edge.
        if user {
            let ink = Ink {
                foreground: colors.foreground,
                ..ink(Style::Plain, colors, background)
            };
            while column < self.width {
                self.put(column, row, ' ', 1, ink);
                column += 1;
            }
        }
    }

    /// Paint a portable scene: every row, its fill, and its cursor.
    pub(super) fn scene(&mut self, scene: &lh_front::Scene<'_>, colors: &Drawn) {
        for (row, line) in scene.rows.iter().enumerate() {
            self.core_row(row, line, colors);
        }
        if let Some(cursor) = scene.cursor {
            self.set_cursor(usize::from(cursor.column), usize::from(cursor.row));
        }
    }

    fn core_row(&mut self, row: usize, line: &lh_front::Row<'_>, colors: &Drawn) {
        if row >= self.height {
            return;
        }
        let user = line.fill == lh_front::Fill::User
            || line
                .spans
                .iter()
                .any(|span| span.style == lh_front::scene::Style::User);
        let background = if user && colors.secondary != Color::Default {
            colors.secondary
        } else {
            colors.background
        };
        let mut column = 0;
        for span in &line.spans {
            let ink = core_ink(span.style, colors, background);
            for ch in span.text.chars() {
                let width = char_columns(ch);
                if width == 0 {
                    if column > 0 {
                        self.append(column - 1, row, ch);
                    }
                    continue;
                }
                if column >= self.width {
                    break;
                }
                self.put(column, row, ch, width, ink);
                column += width;
            }
            if column >= self.width {
                break;
            }
        }
        if user {
            let ink = Ink {
                foreground: colors.foreground,
                ..ink(Style::Plain, colors, background)
            };
            while column < self.width {
                self.put(column, row, ' ', 1, ink);
                column += 1;
            }
        }
    }

    /// Reverse the cells of a drag's rectangle, as the terminal's own
    /// selection would.
    pub(super) fn select(&mut self, top: usize, left: usize, bottom: usize, right: usize) {
        let last = self.height.saturating_sub(1);
        let end = self.width.saturating_sub(1);
        for row in top..=bottom.min(last) {
            let from = if row == top { left.min(end) } else { 0 };
            let to = if row == bottom { right.min(end) } else { end };
            for column in from..=to {
                if let Some(cell) = self.cell_mut(column, row) {
                    cell.ink.reverse = true;
                }
            }
        }
    }

    /// The cells a selection copies: one character a cell, and `None` for the
    /// half of a wide one that shows nothing.
    pub(super) fn drawn(&self) -> Vec<Vec<Option<char>>> {
        (0..self.height)
            .map(|row| {
                (0..self.width)
                    .map(|column| {
                        let cell = &self.cells[row * self.width + column];
                        (!cell.wide).then(|| cell.text.chars().next().unwrap_or(' '))
                    })
                    .collect()
            })
            .collect()
    }

    /// The text of each row, with the empty half of a wide cell left out.
    #[cfg(test)]
    pub(super) fn text(&self) -> Vec<String> {
        (0..self.height)
            .map(|row| {
                (0..self.width)
                    .filter_map(|column| {
                        let cell = &self.cells[row * self.width + column];
                        (!cell.wide).then_some(cell.text.as_str())
                    })
                    .collect()
            })
            .collect()
    }

    /// The whole frame as ANSI, with every cell written. The caller places the
    /// cursor and shows it.
    pub(super) fn ansi(&self) -> String {
        let mut out = String::with_capacity(self.width * self.height * 4);
        for row in 0..self.height {
            out.push_str("\x1b[");
            out.push_str(&(row + 1).to_string());
            out.push_str(";1H\x1b[0m");
            let mut current = Ink::default();
            for column in 0..self.width {
                let cell = &self.cells[row * self.width + column];
                if cell.wide {
                    continue;
                }
                if cell.ink != current {
                    paint(&mut out, cell.ink);
                    current = cell.ink;
                }
                out.push_str(&cell.text);
            }
            out.push_str("\x1b[0m");
        }
        out
    }

    fn cell_mut(&mut self, column: usize, row: usize) -> Option<&mut Cell> {
        (column < self.width && row < self.height)
            .then(|| &mut self.cells[row * self.width + column])
    }

    fn put(&mut self, column: usize, row: usize, ch: char, width: usize, ink: Ink) {
        if column >= self.width || row >= self.height {
            return;
        }
        self.cells[row * self.width + column] = Cell {
            text: ch.to_string(),
            ink,
            wide: false,
        };
        for offset in 1..width {
            if column + offset >= self.width {
                break;
            }
            self.cells[row * self.width + column + offset] = Cell {
                text: String::new(),
                ink,
                wide: true,
            };
        }
    }

    fn append(&mut self, column: usize, row: usize, ch: char) {
        if column >= self.width || row >= self.height {
            return;
        }
        let width = self.width;
        let mut at = column;
        while at > 0 && self.cells[row * width + at].wide {
            at -= 1;
        }
        self.cells[row * width + at].text.push(ch);
    }
}

fn ink(style: Style, colors: &Drawn, background: Color) -> Ink {
    let foreground = match style {
        Style::Plain
        | Style::User
        | Style::Name
        | Style::Bold
        | Style::Italic
        | Style::BoldItalic => colors.foreground,
        Style::Secondary => colors.secondary,
        Style::Badge => colors.foreground,
        Style::Accent | Style::Link | Style::Code => colors.accent,
    };
    let mut ink = Ink {
        foreground,
        background,
        bold: false,
        italic: false,
        reverse: false,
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
        Style::Badge if colors.secondary != Color::Default => {
            ink.background = colors.secondary;
        }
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

fn core_ink(style: lh_front::scene::Style, colors: &Drawn, background: Color) -> Ink {
    let style = match style {
        lh_front::scene::Style::Plain => Style::Plain,
        lh_front::scene::Style::User => Style::User,
        lh_front::scene::Style::Secondary => Style::Secondary,
        lh_front::scene::Style::Accent => Style::Accent,
        lh_front::scene::Style::Name => Style::Name,
        lh_front::scene::Style::Bold => Style::Bold,
        lh_front::scene::Style::Italic => Style::Italic,
        lh_front::scene::Style::BoldItalic => Style::BoldItalic,
        lh_front::scene::Style::Link => Style::Link,
        lh_front::scene::Style::Code => Style::Code,
        lh_front::scene::Style::Badge => Style::Badge,
    };
    ink(style, colors, background)
}

fn paint(out: &mut String, ink: Ink) {
    out.push_str("\x1b[0");
    color(out, ink.foreground, 30, 90);
    color(out, ink.background, 40, 100);
    if ink.bold {
        out.push_str(";1");
    }
    if ink.italic {
        out.push_str(";3");
    }
    out.push('m');
    // Keep reverse as its own sequence: terminals and the tests that read
    // them expect the short form.
    if ink.reverse {
        out.push_str("\x1b[7m");
    }
}

fn color(out: &mut String, color: Color, base: u8, _bright: u8) {
    match color {
        Color::Default => {}
        Color::Index(index) => {
            out.push_str(if base == 30 { ";38;5;" } else { ";48;5;" });
            out.push_str(&index.to_string());
        }
        Color::Rgb(r, g, b) => {
            out.push_str(if base == 30 { ";38;2;" } else { ";48;2;" });
            out.push_str(&format!("{r};{g};{b}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(text: &str) -> Line {
        Line::raw(Style::Plain, text.into())
    }

    #[test]
    fn a_row_maps_to_cells_and_clips_at_the_width() {
        let mut canvas = Canvas::new(4, 1);
        canvas.line(0, &row("abcdef"), &Drawn::default());
        assert_eq!(canvas.text(), ["abcd"]);
        assert_eq!(
            canvas.drawn(),
            [vec![Some('a'), Some('b'), Some('c'), Some('d')]]
        );
    }

    #[test]
    fn wide_cells_keep_one_character_and_one_empty_half() {
        let mut canvas = Canvas::new(4, 1);
        canvas.line(0, &row("a字b"), &Drawn::default());
        assert_eq!(canvas.text(), ["a字b"]);
        assert_eq!(
            canvas.drawn(),
            [vec![Some('a'), Some('字'), None, Some('b')]]
        );
    }

    #[test]
    fn a_users_row_fills_its_background_to_the_frame() {
        let mut canvas = Canvas::new(6, 1);
        let line = Line(vec![(Style::User, "hi".into())]);
        canvas.line(0, &line, &Drawn::default());
        assert_eq!(canvas.text(), ["hi    "]);
        assert!(canvas.ansi().contains(";48;5;8"));
    }

    #[test]
    fn a_name_badge_reverses_with_the_default_accent_and_fills_with_a_color() {
        let line = Line::raw(Style::Name, " parser ".into());
        let mut canvas = Canvas::new(8, 1);
        canvas.line(0, &line, &Drawn::default());
        assert!(canvas.ansi().contains("\x1b[7m"));

        let colors = Drawn {
            background: Color::Rgb(10, 20, 30),
            ..Drawn::default()
        };
        let mut canvas = Canvas::new(8, 1);
        canvas.line(0, &line, &colors);
        assert!(canvas.ansi().contains("38;2;10;20;30"));
        assert!(canvas.ansi().contains("48;5;9"));
    }

    #[test]
    fn a_selection_reverses_the_cells_it_covers() {
        let mut canvas = Canvas::new(4, 2);
        canvas.line(0, &row("abcd"), &Drawn::default());
        canvas.select(0, 1, 0, 2);
        let ansi = canvas.ansi();
        assert_eq!(
            ansi,
            "\x1b[1;1H\x1b[0ma\x1b[0m\x1b[7mbc\x1b[0md\x1b[0m\x1b[2;1H\x1b[0m    \x1b[0m"
        );
    }

    #[test]
    fn every_blank_row_is_written_and_clears_what_was_there() {
        let canvas = Canvas::new(2, 2);
        assert_eq!(
            canvas.ansi(),
            "\x1b[1;1H\x1b[0m  \x1b[0m\x1b[2;1H\x1b[0m  \x1b[0m"
        );
    }

    #[test]
    fn a_plain_row_is_a_golden_frame() {
        let mut canvas = Canvas::new(3, 1);
        canvas.line(0, &row("ok"), &Drawn::default());
        assert_eq!(canvas.ansi(), "\x1b[1;1H\x1b[0mok \x1b[0m");
    }

    #[test]
    fn a_clipped_wide_row_keeps_the_cells_that_fit() {
        let mut canvas = Canvas::new(3, 1);
        canvas.line(0, &row("a字b"), &Drawn::default());
        assert_eq!(canvas.text(), ["a字"]);
        assert_eq!(canvas.drawn(), [vec![Some('a'), Some('字'), None]]);
    }

    #[test]
    fn indexed_and_rgb_inks_are_golden() {
        let colors = Drawn {
            background: Color::Index(2),
            foreground: Color::Index(1),
            secondary: Color::Index(3),
            accent: Color::Rgb(4, 5, 6),
        };
        let mut canvas = Canvas::new(2, 2);
        canvas.line(0, &row("a"), &colors);
        canvas.line(1, &Line(vec![(Style::Accent, "b".into())]), &colors);
        assert_eq!(
            canvas.ansi(),
            concat!(
                "\x1b[1;1H\x1b[0m\x1b[0;38;5;1;48;5;2ma\x1b[0m \x1b[0m",
                "\x1b[2;1H\x1b[0m\x1b[0;38;2;4;5;6;48;5;2mb\x1b[0m \x1b[0m"
            )
        );
    }

    /// The M0 budget probe: a 10 MB transcript, its last sixty rows painted
    /// into a 200x60 frame, every cell written. Run explicitly:
    /// `cargo test --release --lib ui::canvas::tests::ten_megabytes -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement, not a gate"]
    fn ten_megabytes_repaint_a_full_frame() {
        let rows: Vec<Line> = (0..10_000).map(|_| row(&"x".repeat(1_000))).collect();
        assert!(rows.iter().map(|line| line.text().len()).sum::<usize>() >= 10_000_000);
        let start = std::time::Instant::now();
        for _ in 0..100 {
            let mut canvas = Canvas::new(200, 60);
            for (offset, line) in rows[rows.len() - 60..].iter().enumerate() {
                canvas.line(offset, line, &Drawn::default());
            }
            std::hint::black_box(canvas.ansi());
        }
        let frame = start.elapsed() / 100;
        eprintln!("10 MB transcript, 200x60 full frame: {frame:?} per repaint");
        assert!(frame < std::time::Duration::from_millis(16));
    }

    #[test]
    fn a_core_scene_paints_the_same_cells_as_a_line() {
        let scene = lh_front::fixture(lh_front::Size {
            width: 20,
            height: 8,
        });
        let mut canvas = Canvas::new(20, 8);
        canvas.scene(&scene, &Drawn::default());
        let text = canvas.text();
        assert_eq!(text[2].trim_end(), "hello 世界");
        assert_eq!(canvas.cursor(), Some((2, 6)));
        assert_eq!(canvas.drawn()[2][6], Some('世'));
    }

    #[test]
    fn a_user_row_and_badge_are_golden() {
        let mut canvas = Canvas::new(4, 2);
        let user = Line(vec![(Style::User, "u".into())]);
        canvas.line(0, &user, &Drawn::default());
        canvas.line(1, &Line(vec![(Style::Name, "n".into())]), &Drawn::default());
        assert_eq!(
            canvas.ansi(),
            concat!(
                "\x1b[1;1H\x1b[0m\x1b[0;48;5;8mu   \x1b[0m",
                "\x1b[2;1H\x1b[0m\x1b[0;38;5;9m\x1b[7mn\x1b[0m   \x1b[0m"
            )
        );
    }
}
