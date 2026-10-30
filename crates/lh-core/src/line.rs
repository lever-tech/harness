//! Terminal lines: escaped text, and the row a transcript holds before any
//! width is known.
use super::width::char_columns;
use super::width::columns;
use crate::live::Level;
use crate::text;

/// What a span is, which picks its color: the text to read, the user's own
/// words, with a secondary background through their last character, what
/// surrounds them, what needs attention, the session's name, which fills its
/// own background, the reply's own emphasis, in the foreground, set bold or
/// italic by the terminal, and a link's URL, in the accent, set clickable
/// where the terminal takes OSC 8.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
    #[default]
    Plain,
    User,
    Secondary,
    Accent,
    Name,
    Bold,
    Italic,
    BoldItalic,
    Link,
    /// Inline code: the terminal inks it as the accent, and a page sets it in
    /// its code face.
    Code,
}

/// One link a row's text holds: the byte range of `Line::text()` that covers
/// its label, and where it goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub start: usize,
    pub end: usize,
    pub href: String,
}

/// The blank-row rule a row belongs to: the old two-valued kind, kept exactly
/// as it was. A change of `Spacing` sets a row apart with one blank row; rows
/// of one spacing, and calls, lists, fences and notes, never add one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Spacing {
    User,
    #[default]
    Text,
    /// A finished call, which sets itself apart from reply text and from a
    /// note, and folds with the calls beside it.
    Call,
}

/// The tool a call row names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Shell,
    Mcp,
    Agent,
}
impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Tool::Shell => "shell",
            Tool::Mcp => "mcp",
            Tool::Agent => "agent",
        }
    }
    /// The tool a call's own name says: a name this build does not know is a
    /// shell call, as the call's `?` row shows it.
    pub fn of(name: &str) -> Self {
        match name {
            "mcp" => Tool::Mcp,
            "agent" => Tool::Agent,
            _ => Tool::Shell,
        }
    }
}

/// How a call ended, as the record's result says: still waiting, done
/// quietly, or needing attention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallStatus {
    Running,
    Done,
    Attention,
}

/// What a transcript row is. A page groups consecutive rows of one kind; the
/// grid draws the ones whose form depends on a width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    User,
    Paragraph,
    Heading {
        level: u8,
    },
    List {
        depth: u8,
        ordered: bool,
        marker: String,
    },
    Quote,
    /// A rule: the grid expands it to the frame's width.
    Rule,
    FenceOpen {
        lang: String,
    },
    FenceBody,
    FenceClose,
    /// One row of a table: the grid draws the box, and a page a `<table>`.
    Table {
        header: bool,
        cells: Vec<Line>,
    },
    Call {
        tool: Tool,
        status: CallStatus,
        artifact: Option<String>,
    },
    Output,
    Note {
        level: Level,
    },
    Queued {
        ordinal: Option<usize>,
    },
}
impl RowKind {
    /// The kind's name on the wire.
    pub fn name(&self) -> &'static str {
        match self {
            RowKind::User => "user",
            RowKind::Paragraph => "paragraph",
            RowKind::Heading { .. } => "heading",
            RowKind::List { .. } => "list",
            RowKind::Quote => "quote",
            RowKind::Rule => "rule",
            RowKind::FenceOpen { .. } => "fence_open",
            RowKind::FenceBody => "fence_body",
            RowKind::FenceClose => "fence_close",
            RowKind::Table { .. } => "table",
            RowKind::Call { .. } => "call",
            RowKind::Output => "output",
            RowKind::Note { .. } => "note",
            RowKind::Queued { .. } => "queued",
        }
    }
}

/// One transcript row, before any width is known: what it is, its text as
/// spans, the links that text holds, and the spacing it keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Ascending for a row the transcript appends; a row read back from a log
    /// takes an id below the window it is put in front of.
    pub id: u64,
    pub kind: RowKind,
    pub line: Line,
    /// Byte ranges of `line.text()`, covering the label only.
    pub links: Vec<Link>,
    pub space: Spacing,
}
impl Row {
    pub fn new(id: u64, kind: RowKind, line: Line) -> Self {
        Self {
            id,
            kind,
            line,
            links: Vec::new(),
            space: Spacing::Text,
        }
    }
    pub fn text(&self) -> String {
        self.line.text()
    }
    /// The bytes this row holds, as the window budget counts them.
    pub fn bytes(&self) -> usize {
        (self.line.0.iter()).map(|(_, text)| text.len()).sum()
    }
}

/// One terminal line, already escaped, as styled spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line(pub Vec<(Style, String)>);
impl Line {
    pub fn new(style: Style, text: &str) -> Self {
        Self::raw(style, safe(text))
    }
    /// Text that is already escaped.
    pub fn raw(style: Style, text: String) -> Self {
        Self(vec![(style, text)])
    }
    /// Escaped parts, with ` · ` in secondary between them.
    pub fn parts(parts: impl IntoIterator<Item = (Style, String)>) -> Self {
        let mut line = Self(Vec::new());
        for (index, part) in parts.into_iter().enumerate() {
            if index > 0 {
                line.0.push((Style::Secondary, " · ".into()));
            }
            line.0.push(part);
        }
        line
    }
    /// Add escaped text.
    pub fn and(mut self, style: Style, text: String) -> Self {
        self.0.push((style, text));
        self
    }
    pub fn text(&self) -> String {
        self.0.iter().map(|(_, text)| text.as_str()).collect()
    }
    /// The longest prefix that fits in `width` columns.
    pub fn clip(mut self, width: usize) -> Self {
        let mut left = width;
        for index in 0..self.0.len() {
            let text = &mut self.0[index].1;
            let before = text.len();
            *text = clip(text, left);
            left -= columns(text);
            if text.len() < before {
                self.0.truncate(index + 1);
                break;
            }
        }
        self.0.retain(|(_, text)| !text.is_empty());
        self
    }
    /// The rows `self` takes at `width` columns, spans and styles kept: a row
    /// ends wherever it is full, as the terminal would break it, and a cell
    /// wider than the row keeps one of its own. A line with no text is one
    /// blank row.
    pub fn wrap(&self, width: usize) -> Vec<Line> {
        let width = width.max(1);
        // A row with no cells keeps the spans it has: a blank row of the
        // user's message still carries the style that fills it.
        if self.0.iter().all(|(_, text)| text.is_empty()) {
            return vec![self.clone()];
        }
        let mut rows = vec![Line(Vec::new())];
        let mut column = 0;
        let mut cell = String::new();
        for (style, text) in &self.0 {
            for ch in text.chars() {
                cell.clear();
                shown(ch, &mut cell);
                let cells = columns(&cell);
                if column + cells > width && column > 0 {
                    rows.push(Line(Vec::new()));
                    column = 0;
                }
                let row = rows.last_mut().unwrap();
                match row.0.last_mut() {
                    Some((last, run)) if last == style => run.push_str(&cell),
                    _ => row.0.push((*style, cell.clone())),
                }
                column += cells;
            }
        }
        rows
    }
}

/// One terminal line: tabs as spaces, every control and bidi character escaped.
pub fn safe(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        shown(ch, &mut out);
    }
    out
}
fn shown(ch: char, out: &mut String) {
    match ch {
        '\t' => out.push_str("    "),
        ch => text::push(out, ch, &[]),
    }
}
/// The longest prefix that fits in `width` columns.
pub fn clip(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut columns = 0;
    for ch in text.chars() {
        columns += char_columns(ch);
        if columns > width {
            break;
        }
        out.push(ch);
    }
    out
}
/// Token counts: `850`, `1k`, `1.1k`, `12k`, `1200k`. One decimal below
/// 10k, none from there, and never a trailing `.0`. Never millions: a context
/// that big still moves in steps of 1k.
pub fn tokens(tokens: u64) -> String {
    if tokens < 1000 {
        return tokens.to_string();
    }
    let value = tokens as f64 / 1e3;
    if value < 9.95 {
        let text = format!("{value:.1}");
        format!("{}k", text.strip_suffix(".0").unwrap_or(&text))
    } else {
        format!("{value:.0}k")
    }
}
/// `1 line`, `2 lines`.
pub fn plural(count: usize, word: &str) -> String {
    let s = if count == 1 { "" } else { "s" };
    format!("{count} {word}{s}")
}

/// `text` after `prefix`, broken into rows of `width` columns at its own
/// newlines and wherever a row is full, with `hang` starting every row after
/// the first; the cell of byte offset `at` comes back with them. Every
/// control and bidi character is escaped, so nothing printed can move the
/// cursor or reorder a row.
pub fn layout(
    text: &str,
    prefix: &str,
    hang: &str,
    width: usize,
    at: usize,
) -> (Vec<String>, usize, usize) {
    let mut rows = vec![String::from(prefix)];
    let mut column = columns(prefix);
    let mut cursor = (0, column);
    let mut cell = String::new();
    for (index, ch) in text.char_indices() {
        if ch == '\n' {
            if index == at {
                cursor = (rows.len() - 1, column);
            }
            rows.push(String::from(hang));
            column = columns(hang);
            continue;
        }
        cell.clear();
        shown(ch, &mut cell);
        let cells = columns(&cell);
        if column + cells > width && column > columns(hang) {
            rows.push(String::from(hang));
            column = columns(hang);
        }
        if index == at {
            cursor = (rows.len() - 1, column);
        }
        rows.last_mut().unwrap().push_str(&cell);
        column += cells;
    }
    if at == text.len() {
        cursor = (rows.len() - 1, column);
    }
    (rows, cursor.0, cursor.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipping_counts_scalars_and_keeps_styles() {
        let line =
            Line::raw(Style::Accent, "中".into()).and(Style::Plain, "e\u{301}\u{17d8}x".into());
        assert_eq!(
            line.clone().clip(3).0,
            [
                (Style::Accent, "中".into()),
                (Style::Plain, "e\u{301}".into()),
            ]
        );
        assert_eq!(
            line.clip(6).0,
            [
                (Style::Accent, "中".into()),
                (Style::Plain, "e\u{301}\u{17d8}".into()),
            ]
        );
        assert_eq!(clip("中a", 1), "");
        assert_eq!(clip("中a", 2), "中");
    }

    #[test]
    fn scalar_clipping_can_split_sequences() {
        // A trailing joiner can survive a cut; grapheme clipping is not promised.
        assert_eq!(clip("👩\u{200d}💻", 2), "👩\u{200d}");
        let line = Line::raw(Style::Plain, "♥\u{fe0f}x".into()).clip(1);
        assert_eq!(line.text(), "♥\u{fe0f}");
        assert_eq!(columns(&line.text()), 1);
    }

    #[test]
    fn layout_cursors_count_escaped_controls_and_scalar_sequences() {
        let text = "\0\x1b\t\u{202e}中e\u{301}👩\u{200d}💻♥\u{fe0f}⌚\u{fe0e}\u{17d8}";
        let shown = safe(text);
        assert_eq!(
            shown,
            "\\u{0}\\u{1b}    \\u{202e}中e\u{301}👩\u{200d}💻♥\u{fe0f}⌚\u{fe0e}\u{17d8}"
        );
        assert_eq!(columns(&shown), 36);
        for at in text.char_indices().map(|(at, _)| at).chain([text.len()]) {
            let (rows, row, column) = layout(text, "› ", "", 80, at);
            assert_eq!(rows, [format!("› {shown}")]);
            assert_eq!(row, 0);
            assert_eq!(column, 2 + columns(&safe(&text[..at])), "byte {at}");
        }
    }

    #[test]
    fn oversized_scalars_stay_atomic_on_narrow_rows_with_or_without_indent() {
        let cell = "\u{17d8}";
        let text = format!("{cell}a");
        for width in [1, 2] {
            assert_eq!(clip(cell, width), "");
            for (prefix, hang) in [("", ""), ("$ ", "  ")] {
                // Existing layout policy: one atomic cell may exceed the row,
                // even after indentation. This does not emulate terminal wrap.
                for (at, expected_row, expected_column) in [
                    (0, 0, columns(prefix)),
                    (cell.len(), 1, columns(hang)),
                    (text.len(), 1, columns(hang) + 1),
                ] {
                    let (rows, row, column) = layout(&text, prefix, hang, width, at);
                    assert_eq!(rows, [format!("{prefix}{cell}"), format!("{hang}a")]);
                    assert_eq!(columns(&rows[0]), columns(prefix) + 3);
                    assert!(columns(&rows[0]) > width);
                    assert_eq!((row, column), (expected_row, expected_column));
                }
            }
        }
        assert_eq!(clip(&text, 3), cell);
    }

    #[test]
    fn soft_hyphen_shares_a_cursor_column_with_the_following_scalar() {
        let text = "a\u{ad}b";
        for (at, expected) in [(1, 1), ("a\u{ad}".len(), 1), (text.len(), 2)] {
            let (rows, row, column) = layout(text, "", "", 2, at);
            assert_eq!(rows, [text]);
            assert_eq!((row, column), (0, expected));
        }
        assert_eq!(clip(text, 1), "a\u{ad}");
    }

    #[test]
    fn wrapped_and_new_rows_start_at_the_left() {
        let (rows, row, column) = layout("ab\ncd", "\u{203a} ", "", 4, 4);
        assert_eq!(rows, ["\u{203a} ab", "cd"]);
        assert_eq!((row, column), (1, 1));
        let (rows, ..) = layout("abcd", "\u{203a} ", "", 3, 2);
        assert_eq!(rows, ["\u{203a} a", "bcd"]);
    }

    #[test]
    fn later_rows_hang_under_the_prefix_and_escapes_count_columns() {
        // The hang starts every row after the first, at its own width.
        let (rows, ..) = layout("abcd", "? ", "  ", 3, 0);
        assert_eq!(rows, ["? a", "  b", "  c", "  d"]);
        // A control character becomes several columns of text, and a tab
        // four spaces; neither moves the cursor.
        let (rows, _, _) = layout("a\x1b\tb", "", "", 80, 0);
        assert_eq!(rows, ["a\\u{1b}    b"]);
    }

    #[test]
    fn lines_clip_across_spans() {
        let line = Line::raw(Style::Accent, "$ ".into()).and(Style::Plain, "ls -la".into());
        let clipped = line.clone().clip(4);
        assert_eq!(
            clipped.0,
            [(Style::Accent, "$ ".into()), (Style::Plain, "ls".into())]
        );
        assert_eq!(line.clone().clip(1).0, [(Style::Accent, "$".into())]);
        assert_eq!(line.clip(20).text(), "$ ls -la");
    }

    #[test]
    fn clipping_keeps_a_prefix_even_when_later_spans_would_fit() {
        for spans in [
            ["中", "a", "b"],
            ["p中", "a", "\u{301}"],
            ["\u{17d8}", "a", "b"],
            ["p\u{17d8}", "a", "\u{301}"],
        ] {
            let line = Line::raw(Style::Accent, spans[0].into())
                .and(Style::Plain, spans[1].into())
                .and(Style::Secondary, spans[2].into());
            let plain = spans.concat();
            for width in 0..=8 {
                let clipped = line.clone().clip(width);
                assert_eq!(clipped.text(), clip(&plain, width), "{spans:?} at {width}");
                assert!(columns(&clipped.text()) <= width);
            }
        }
    }

    #[test]
    fn wrapping_keeps_every_style_and_breaks_where_the_row_fills() {
        let line = Line::raw(Style::Accent, "$ ".into())
            .and(Style::Plain, "abcdef".into())
            .and(Style::Bold, "gh".into());
        let rows = line.wrap(4);
        let texts: Vec<String> = rows.iter().map(Line::text).collect();
        assert_eq!(texts, ["$ ab", "cdef", "gh"]);
        assert_eq!(rows[0].0[0], (Style::Accent, "$ ".into()));
        assert_eq!(rows[1].0, [(Style::Plain, "cdef".into())]);
        assert_eq!(rows[2].0, [(Style::Bold, "gh".into())]);
        // What already fits is the line itself; no text is one blank row.
        assert_eq!(line.wrap(80), std::slice::from_ref(&line));
        assert_eq!(Line(Vec::new()).wrap(10), [Line(Vec::new())]);
        // A cell wider than the row keeps a row of its own.
        let wide = Line::raw(Style::Plain, "\u{17d8}a".into());
        assert_eq!(wide.wrap(1).len(), 2);
        assert_eq!(wide.wrap(1)[1].text(), "a");
    }

    #[test]
    fn token_counts_round_into_one_unit() {
        let cases = [
            (850, "850"),
            (999, "999"),
            (1000, "1k"),
            (1049, "1k"),
            (1100, "1.1k"),
            (9_949, "9.9k"),
            (9_960, "10k"),
            (12_400, "12k"),
            (128_000, "128k"),
            (999_499, "999k"),
            (999_500, "1000k"),
            (1_234_567, "1235k"),
            (1_000_000_000, "1000000k"),
        ];
        for (count, text) in cases {
            assert_eq!(tokens(count), text, "{count}");
        }
        assert_eq!(plural(1, "line"), "1 line");
        assert_eq!(plural(0, "line"), "0 lines");
    }
}
