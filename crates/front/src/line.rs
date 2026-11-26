//! Terminal lines: escaped text, and the row a transcript holds before any
//! width is known.
use super::width::columns;
use lh_core::text;

/// What a span is for. It says nothing of how it looks: a theme gives each
/// role its look, and the terminal and a page each draw that their own way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Style {
    /// What the model says, and anything with no other role.
    #[default]
    Text,
    /// What the person wrote: a prompt in the history, the draft. A row of
    /// the history stands on the ground of `Paper`; the draft names no ground.
    Prompt,
    /// The ground of what the person wrote: a row of the history in its
    /// background, across the width.
    Paper,
    /// What stands around the conversation: output, facts, times, hints.
    Muted,
    /// What only holds the screen together: tree marks, borders, rules.
    Chrome,
    Heading,
    /// The mark that opens a list item.
    Marker,
    /// Inline code.
    Code,
    Link,
    Strong,
    Emphasis,
    /// Both at once. A theme does not name it: it is the two laid together.
    StrongEmphasis,
    /// What waits for the person's answer.
    Ask,
    /// What the client tells the person in passing.
    Notice,
    /// What went wrong.
    Fault,
    /// Where the person is: the block or the menu row under the cursor, and
    /// a floating piece such as the way back from a scroll.
    Selection,
}

impl Style {
    /// The roles a theme names, each with its name there.
    pub const ROLES: [(Self, &'static str); 15] = [
        (Self::Text, "text"),
        (Self::Prompt, "prompt"),
        (Self::Paper, "paper"),
        (Self::Muted, "muted"),
        (Self::Chrome, "chrome"),
        (Self::Heading, "heading"),
        (Self::Marker, "marker"),
        (Self::Code, "code"),
        (Self::Link, "link"),
        (Self::Strong, "strong"),
        (Self::Emphasis, "emphasis"),
        (Self::Ask, "ask"),
        (Self::Notice, "notice"),
        (Self::Fault, "fault"),
        (Self::Selection, "selection"),
    ];
}

/// One link a row's text holds: the byte range of `Line::text()` that covers
/// its label, and where it goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub start: usize,
    pub end: usize,
    pub href: String,
}

/// What a transcript row is. A page groups consecutive rows of one kind; the
/// grid draws the ones whose form depends on a width.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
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
        /// Language/info bytes in the logical row, never a duplicate string.
        lang: std::ops::Range<usize>,
    },
    FenceBody,
    FenceClose,
    /// One row of a table. The grid draws the box, and a page gets a `<table>`.
    Table {
        header: bool,
        cells: Vec<Cell>,
    },
}
/// One Markdown table cell and its inline link ranges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub line: Line,
    pub links: Vec<Link>,
}
/// One transcript row, before any width is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub kind: RowKind,
    pub line: Line,
    /// Byte ranges of `line.text()`, covering the label only.
    pub links: Vec<Link>,
}
impl Row {
    pub fn new(kind: RowKind, line: Line) -> Self {
        Self {
            kind,
            line,
            links: Vec::new(),
        }
    }
    pub fn text(&self) -> String {
        self.line.text()
    }
}

/// One terminal line, already escaped, as styled spans, on a ground.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    pub spans: Vec<(Style, String)>,
    /// The role whose ground the row stands on: its background runs the
    /// row's whole width, and a span that names no color takes its own.
    pub paper: Option<Style>,
    /// Drawn fainter so another block keeps the eye.
    pub dim: bool,
}
impl Line {
    pub fn new(style: Style, text: &str) -> Self {
        Self::raw(style, safe(text))
    }
    /// The text is used as given, so it must be escaped already.
    pub fn raw(style: Style, text: String) -> Self {
        Self {
            spans: vec![(style, text)],
            paper: None,
            dim: false,
        }
    }
    /// Escaped parts, with ` · ` in the secondary style between them.
    pub fn parts(parts: impl IntoIterator<Item = (Style, String)>) -> Self {
        let mut line = Self::default();
        for (index, part) in parts.into_iter().enumerate() {
            if index > 0 {
                line.spans.push((Style::Muted, " · ".into()));
            }
            line.spans.push(part);
        }
        line
    }
    /// Appends one span of text that is escaped already.
    pub fn and(mut self, style: Style, text: String) -> Self {
        self.spans.push((style, text));
        self
    }
    /// The row on this role's ground, its background across the whole width.
    pub fn on(mut self, paper: Option<Style>) -> Self {
        self.paper = paper;
        self
    }
    /// The row drawn fainter, preserving its own span styles and ground.
    pub fn dimmed(mut self, dim: bool) -> Self {
        self.dim = dim;
        self
    }
    pub fn text(&self) -> String {
        self.spans.iter().map(|(_, text)| text.as_str()).collect()
    }
    /// Trims the line to the longest prefix that fits in `width` columns.
    pub fn clip(mut self, width: usize) -> Self {
        let text = self.text();
        let end = clip_end(&text, width);
        let mut at = 0;
        for (_, text) in &mut self.spans {
            let keep = end.saturating_sub(at).min(text.len());
            at += text.len();
            text.truncate(keep);
        }
        self.spans.retain(|(_, text)| !text.is_empty());
        self
    }
    pub fn wrap(&self, width: usize) -> Vec<Line> {
        self.wrap_range(width, 0..usize::MAX, |_, _| {}).0
    }
    /// Wraps to `width` columns, indenting continuation rows by `indent` spaces
    /// (falling back to `0` when `indent >= width`).
    pub fn wrap_indent(&self, width: usize, indent: usize) -> Vec<Line> {
        self.wrap_with(width, Some(indent), 0..usize::MAX, |_, _| {})
            .0
    }
    /// The screen rows `wrap` would keep at `width`, from that one geometry and
    /// owning none of them: a caller measuring a layout pays for the count only.
    pub fn rows(&self, width: usize) -> usize {
        self.wrap_range(width, 0..0, |_, _| {}).1
    }
    /// Full-layout callers collect every start. Viewport and copy callers
    /// keep sparse source/selected-row geometry through `wrap_range` below.
    #[cfg(test)]
    fn wrap_map(&self, width: usize) -> (Vec<Line>, Vec<usize>) {
        let mut starts = Vec::new();
        let (rows, _) = self.wrap_range(width, 0..usize::MAX, |_, byte| starts.push(byte));
        (rows, starts)
    }
    /// Counts every screen row but owns styled `Line`s only in `requested`, and
    /// reports source starts as it crosses them without keeping a dense per-wrap
    /// vector. Gaps, hanging indent, and cross-span display clusters follow this
    /// one policy for the full, measured, and viewport projections.
    pub(crate) fn wrap_range(
        &self,
        width: usize,
        requested: std::ops::Range<usize>,
        started: impl FnMut(usize, usize),
    ) -> (Vec<Line>, usize) {
        self.wrap_with(width, None, requested, started)
    }
    fn wrap_with(
        &self,
        width: usize,
        hang: Option<usize>,
        requested: std::ops::Range<usize>,
        mut started: impl FnMut(usize, usize),
    ) -> (Vec<Line>, usize) {
        let text = self.text();
        let width = width.max(1);
        let leading = text.bytes().take_while(|b| *b == b' ').count();
        // An overwide leading gap is omitted, not rendered at source byte 0,
        // while an exact-width gap keeps the row policy, blank rows included.
        let first = if leading > width { leading } else { 0 };
        started(0, first);
        if text.is_empty() {
            return (
                if requested.contains(&0) {
                    vec![self.clone()]
                } else {
                    Vec::new()
                },
                1,
            );
        }

        let indent = match hang {
            Some(hang) if hang < width => hang,
            Some(_) => 0,
            None if leading < width => leading,
            None => 0,
        };
        let spans: Vec<usize> = if requested.is_empty() {
            Vec::new()
        } else {
            self.spans
                .iter()
                .scan(0, |at, (_, text)| {
                    let start = *at;
                    *at += text.len();
                    Some(start)
                })
                .collect()
        };
        let mut rows = Vec::new();
        let mut index = 0;
        let mut current = requested.contains(&0).then(|| Line {
            paper: self.paper,
            dim: self.dim,
            ..Line::default()
        });
        let mut next = |current: &mut Option<Line>, byte| {
            if let Some(line) = current.take() {
                rows.push(line);
            }
            index += 1;
            started(index, byte);
            *current = requested.contains(&index).then(|| match hang {
                Some(_) if indent > 0 => Line::raw(Style::Text, " ".repeat(indent))
                    .on(self.paper)
                    .dimmed(self.dim),
                Some(_) => Line {
                    paper: self.paper,
                    dim: self.dim,
                    ..Line::default()
                },
                None => self.slice(0..indent),
            });
        };

        let mut used = 0;
        let mut row_start = 0;
        let mut row_floor = indent.max(if leading < width { leading } else { 0 });
        let mut at = first;
        let mut overflow_gap = false;
        // Split only at ASCII gaps; each word then splits at display clusters.
        while at < text.len() {
            let gap = text.as_bytes()[at] == b' ';
            let end = text[at..]
                .char_indices()
                .find(|(_, ch)| (*ch == ' ') != gap)
                .map_or(text.len(), |(n, _)| at + n);
            let word = &text[at..end];
            let cells = columns(word);
            if gap {
                if used + cells <= width {
                    if let Some(line) = &mut current {
                        self.append_range(line, at..end, &spans);
                    }
                    used += cells;
                } else {
                    // An omitted gap cannot make its following word appear
                    // adjacent to this row's text. Defer the break until that
                    // word so a trailing gap never creates an empty row.
                    overflow_gap = used > row_start;
                }
            } else {
                if overflow_gap || (used + cells > width && used > row_floor) {
                    if let Some(line) = &mut current {
                        trim_gap(line);
                    }
                    next(&mut current, at);
                    used = indent;
                    row_start = indent;
                    row_floor = indent;
                }
                overflow_gap = false;
                let mut from = at;
                for cluster in crate::width::clusters(word) {
                    let cells = columns(cluster);
                    if used + cells > width && used > row_floor {
                        next(&mut current, from);
                        used = indent;
                        row_start = indent;
                        row_floor = indent;
                    }
                    if let Some(line) = &mut current {
                        self.append_range(line, from..from + cluster.len(), &spans);
                    }
                    used += cells;
                    from += cluster.len();
                }
            }
            at = end;
        }
        if let Some(line) = current {
            rows.push(line);
        }
        (rows, index + 1)
    }
    fn append_range(&self, row: &mut Line, range: std::ops::Range<usize>, starts: &[usize]) {
        let first = starts
            .partition_point(|at| *at <= range.start)
            .saturating_sub(1);
        let mut at = starts.get(first).copied().unwrap_or(0);
        for (style, text) in self.spans.iter().skip(first) {
            let from = range.start.saturating_sub(at).min(text.len());
            let to = range.end.saturating_sub(at).min(text.len());
            if from < to {
                match row.spans.last_mut() {
                    Some((last, run)) if last == style => run.push_str(&text[from..to]),
                    _ => row.spans.push((*style, text[from..to].to_owned())),
                }
            }
            at += text.len();
            if at >= range.end {
                break;
            }
        }
    }
    fn slice(&self, range: std::ops::Range<usize>) -> Line {
        let mut out = Vec::new();
        let mut at = 0;
        for (style, text) in &self.spans {
            let from = range.start.saturating_sub(at).min(text.len());
            let to = range.end.saturating_sub(at).min(text.len());
            if from < to {
                out.push((*style, text[from..to].to_owned()));
            }
            at += text.len();
            if at >= range.end {
                break;
            }
        }
        Line {
            spans: out,
            paper: self.paper,
            dim: self.dim,
        }
    }
}

/// Borrow unchanged display text; allocate only when the shared escape policy
/// needs to replace a control, tab or bidi character.
pub(crate) fn safe_borrowed(text: &str) -> std::borrow::Cow<'_, str> {
    if text.chars().any(text::moves) {
        std::borrow::Cow::Owned(safe(text))
    } else {
        std::borrow::Cow::Borrowed(text)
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

fn trim_gap(line: &mut Line) {
    while let Some((_, text)) = line.spans.last_mut() {
        text.truncate(text.trim_end_matches(' ').len());
        if !text.is_empty() {
            break;
        }
        line.spans.pop();
    }
}
fn clip_end(text: &str, width: usize) -> usize {
    let mut used = 0;
    let mut end = 0;
    for cluster in crate::width::clusters(text) {
        used += columns(cluster);
        if used > width {
            break;
        }
        end += cluster.len();
    }
    end
}
/// The longest prefix that fits, never part of a display cluster.
#[cfg(test)]
fn clip(text: &str, width: usize) -> String {
    text[..clip_end(text, width)].to_owned()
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

/// A model's window in brief: `1M`, `1.5M`, and below where `tokens` would
/// round up to `1000k`, what `tokens` says. One decimal, no trailing zero.
pub fn token_window(count: u64) -> String {
    if count < 999_500 {
        return tokens(count);
    }
    let millions = count as f64 / 1e6;
    let text = format!("{millions:.1}");

    format!("{}M", text.strip_suffix(".0").unwrap_or(&text))
}

#[cfg(test)]
#[path = "line/tests.rs"]
mod tests;
