//! Terminal lines: escaped text, and the row a transcript holds before any
//! width is known.
use super::width::char_columns;
use super::width::columns;
use lh_core::live::Level;
use lh_core::text;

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
    /// A floating piece of its own, such as the way back from a scroll: the
    /// secondary color behind the foreground's text, only as wide as the
    /// words it holds.
    Badge,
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
    /// The rows `self` takes at `width` columns, spans and styles kept. A row
    /// breaks at the last space that fits, so a word stays whole where it can,
    /// and a word wider than a row is cut where the row fills. A row's own
    /// indentation hangs under every row it takes. A line with no text is one
    /// blank row.
    pub fn wrap(&self, width: usize) -> Vec<Line> {
        // A row with no cells keeps the spans it has: a blank row of the
        // user's message still carries the style that fills it.
        if self.0.iter().all(|(_, text)| text.is_empty()) {
            return vec![self.clone()];
        }
        (self.rows(width).into_iter()).map(Line::of_cells).collect()
    }
    /// The rows this line takes at `width`, as cells and styles: what `wrap`
    /// makes, before the cells are joined into spans.
    fn rows(&self, width: usize) -> Vec<Vec<(char, Style)>> {
        let width = width.max(1);
        let words = self.words();
        if words.iter().all(|word| word.is_empty()) {
            return vec![self.cells()];
        }
        // The line's own indentation, kept under every row it takes: an
        // indented row stays indented, and a wrapped one reads as its own.
        let mut hang: Vec<(char, Style)> = Vec::new();
        if let Some(first) = words.first().filter(|word| is_gap(word)) {
            let cells: usize = first.iter().map(|(ch, _)| char_columns(*ch)).sum();
            if cells < width {
                hang.clone_from(first);
            }
        }
        let hang_width = hang_width(&hang);
        let mut rows: Vec<Vec<(char, Style)>> = vec![Vec::new()];
        let mut used = 0;
        for word in &words {
            let cells: usize = word.iter().map(|(ch, _)| char_columns(*ch)).sum();
            if is_gap(word) {
                // A gap goes where it fits, and one that does not fit goes:
                // a row never starts with the space it broke at.
                if used + cells <= width {
                    rows.last_mut().unwrap().extend(word.iter().cloned());
                    used += cells;
                }
                continue;
            }
            if used + cells > width && used > hang_width {
                let row = rows.last_mut().unwrap();
                while row.last().is_some_and(|(ch, _)| *ch == ' ') {
                    row.pop();
                }
                rows.push(hang.clone());
                used = hang_width;
            }
            for (ch, style) in word {
                let cells = char_columns(*ch);
                if used + cells > width && used > hang_width {
                    let row = rows.last_mut().unwrap();
                    while row.last().is_some_and(|(ch, _)| *ch == ' ') {
                        row.pop();
                    }
                    rows.push(hang.clone());
                    used = hang_width;
                }
                rows.last_mut().unwrap().push((*ch, *style));
                used += cells;
            }
        }
        rows
    }
    /// The line's cells, as they are.
    fn cells(&self) -> Vec<(char, Style)> {
        (self.0.iter())
            .flat_map(|(style, text)| text.chars().map(|ch| (ch, *style)))
            .collect()
    }
    /// The line as words and as the gaps between them, each keeping its own
    /// styles: a break can then drop a gap and keep a word whole.
    fn words(&self) -> Vec<Vec<(char, Style)>> {
        let mut words: Vec<Vec<(char, Style)>> = Vec::new();
        let mut word: Vec<(char, Style)> = Vec::new();
        for (style, text) in &self.0 {
            for ch in text.chars() {
                if ch == ' ' {
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                    match words.last_mut() {
                        Some(last) if is_gap(last) => last.push((ch, *style)),
                        _ => words.push(vec![(ch, *style)]),
                    }
                } else {
                    word.push((ch, *style));
                }
            }
        }
        if !word.is_empty() {
            words.push(word);
        }
        words
    }
    /// The line from cells, their styles joined into spans and runs of one
    /// style kept together.
    fn of_cells(cells: Vec<(char, Style)>) -> Line {
        let mut line = Line(Vec::new());
        for (ch, style) in cells {
            let mut cell = String::new();
            shown(ch, &mut cell);
            match line.0.last_mut() {
                Some((last, run)) if *last == style => run.push_str(&cell),
                _ => line.0.push((style, cell)),
            }
        }
        line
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

/// The cells `cells` take.
fn hang_width(cells: &[(char, Style)]) -> usize {
    cells.iter().map(|(ch, _)| char_columns(*ch)).sum()
}
/// Whether these cells are one run of a row's own blank: the gap a break
/// drops rather than carries.
fn is_gap(cells: &[(char, Style)]) -> bool {
    cells.first().is_some_and(|(ch, _)| *ch == ' ')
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

/// Where a row's trailing gap begins: its byte, its column, and how many
/// marks the row holds, so a word that does not fit takes the gap with it.
type Gap = (usize, usize, usize);

/// One row of a laid-out text: what it holds, and the byte offset, column and
/// width of every character of the text on it.
struct Wrapped {
    text: String,
    marks: Vec<(usize, usize, usize)>,
}
impl Wrapped {
    fn new(text: String) -> Self {
        Self {
            text,
            marks: Vec::new(),
        }
    }
    /// Where the gap this row ends with begins.
    fn gap(&self) -> Gap {
        (self.text.len(), columns(&self.text), self.marks.len())
    }
    /// Drop the gap this row ends with.
    fn cut(&mut self, (bytes, _, marks): Gap) {
        self.text.truncate(bytes);
        self.marks.truncate(marks);
    }
}

/// `text` after `prefix`, broken into rows of `width` columns at its own
/// newlines and between its words, with `hang` starting every row after the
/// first; the cell of byte offset `at` comes back with them. A word wider than
/// a row is cut where the row fills, and the space a row breaks at is dropped.
/// Every control and bidi character is escaped, so nothing printed can move
/// the cursor or reorder a row.
pub fn layout(
    text: &str,
    prefix: &str,
    hang: &str,
    width: usize,
    at: usize,
) -> (Vec<String>, usize, usize) {
    let width = width.max(1);
    let hang_width = columns(hang);
    // Each row's text, and the offset and column of every character it holds:
    // a byte the rows dropped, such as the space a break took, asks for the
    // row that preceded it.
    let mut rows: Vec<Wrapped> = vec![Wrapped::new(String::from(prefix))];
    let mut used = columns(prefix);
    // Where the row's trailing gap began: the place a word that does not fit
    // breaks, so the gap goes with it.
    let mut gap: Option<Gap> = None;
    let mut cell = String::new();
    for (index, ch) in text.char_indices() {
        if ch == '\n' {
            rows.push(Wrapped::new(String::from(hang)));
            used = hang_width;
            gap = None;
            continue;
        }
        cell.clear();
        shown(ch, &mut cell);
        let cells = columns(&cell);
        if ch == ' ' {
            // A gap that does not fit goes: a row never starts with the
            // space it broke at.
            if used + cells > width {
                continue;
            }
            if gap.is_none() {
                let row = rows.last().unwrap();
                gap = Some(row.gap());
            }
        } else if used + cells > width && used > hang_width {
            if let Some(gap) = gap.take() {
                rows.last_mut().unwrap().cut(gap);
            }
            rows.push(Wrapped::new(String::from(hang)));
            used = hang_width;
        }
        // A gap is only a gap at the row's end: a word after it makes it
        // part of the row.
        if ch != ' ' {
            gap = None;
        }
        let row = rows.last_mut().unwrap();
        row.marks.push((index, used, cells));
        row.text.push_str(&cell);
        used += cells;
    }
    let mut cursor = (0, columns(prefix));
    'rows: for (index, row) in rows.iter().enumerate() {
        for &(offset, column, cells) in &row.marks {
            if offset == at {
                cursor = (index, column);
                break 'rows;
            }
            if offset > at {
                break 'rows;
            }
            cursor = (index, column + cells);
        }
    }
    // The end of the text is the end of the row it left open, which no
    // character of the text holds.
    if at == text.len() {
        cursor = (rows.len() - 1, used);
    }
    (
        rows.into_iter().map(|row| row.text).collect(),
        cursor.0,
        cursor.1,
    )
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
    fn wrapping_keeps_every_style_and_breaks_between_words() {
        let line = Line::raw(Style::Accent, "$ ".into())
            .and(Style::Plain, "ls -la file".into())
            .and(Style::Bold, " done".into());
        let rows = line.wrap(8);
        let texts: Vec<String> = rows.iter().map(Line::text).collect();
        assert_eq!(texts, ["$ ls -la", "file", "done"]);
        assert_eq!(rows[0].0[0], (Style::Accent, "$ ".into()));
        assert_eq!(rows[1].0, [(Style::Plain, "file".into())]);
        assert_eq!(rows[2].0, [(Style::Bold, "done".into())]);
        // What already fits is the line itself; no text is one blank row.
        assert_eq!(line.wrap(80), std::slice::from_ref(&line));
        assert_eq!(Line(Vec::new()).wrap(10), [Line(Vec::new())]);
        // A cell wider than the row keeps a row of its own.
        let wide = Line::raw(Style::Plain, "\u{17d8}a".into());
        assert_eq!(wide.wrap(1).len(), 2);
        assert_eq!(wide.wrap(1)[1].text(), "a");
    }

    #[test]
    fn a_word_wider_than_the_row_is_cut_and_an_indented_row_stays_indented() {
        // A word no row can hold is cut where the row fills.
        let url = Line::raw(Style::Plain, "see https://example.com/a/b now".into());
        let texts = |line: &Line, width| -> Vec<String> {
            (line.wrap(width).iter()).map(Line::text).collect()
        };
        assert_eq!(
            texts(&url, 10),
            ["see", "https://ex", "ample.com/", "a/b now"]
        );
        // The line's own indentation hangs under every row it takes, as an
        // indented code row reads.
        let code = Line::raw(Style::Secondary, "    one two three".into());
        assert_eq!(texts(&code, 9), ["    one", "    two", "    three"]);
        // A break never leaves the space it broke at at a row's end, and a
        // row never starts with it.
        let prose = Line::raw(Style::Plain, "one two   three".into());
        assert_eq!(texts(&prose, 5), ["one", "two", "three"]);
        // Wide characters count their columns.
        let wide = Line::raw(Style::Plain, "中文字 ab".into());
        assert_eq!(texts(&wide, 7), ["中文字", "ab"]);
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
