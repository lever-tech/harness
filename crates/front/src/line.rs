//! Terminal lines: escaped text, and the row a transcript holds before any
//! width is known.
use super::{
    source::{RowSource, Slot},
    width::columns,
};
use lh_core::text;
use std::{borrow::Cow, ops::Range, sync::Arc};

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
    /// The parts of a text that answer what was typed: why a row of a menu
    /// is one of the rows.
    Match,
    /// A word of the draft that no dictionary has.
    Misspelled,
    /// The words of a header work is still going in leaves behind while the
    /// shine sweeps over them: its base, an edge either side of its crown,
    /// and the crown.
    ShineBase,
    ShineEdge,
    ShineCore,
}

impl Style {
    /// The roles a theme names, each with its name there.
    pub const ROLES: [(Self, &'static str); 20] = [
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
        (Self::Match, "match"),
        (Self::Misspelled, "misspelled"),
        (Self::ShineBase, "shine_base"),
        (Self::ShineEdge, "shine_edge"),
        (Self::ShineCore, "shine_core"),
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
        /// The spaces the marker stands after, as written.
        indent: u8,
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
    /// One row of a table. The grid draws its columns, and a page gets a
    /// `<table>`.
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
    /// Where its text came from, moved into the layout's `RowSource` when the
    /// cell is placed: transport, never a second stored copy.
    pub source: Option<RowSource>,
}
/// One transcript row, before any width is known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub kind: RowKind,
    pub line: Line,
    /// Byte ranges of `line.text()`, covering the label only.
    pub links: Vec<Link>,
    /// Where its text came from, moved into the layout's `RowSource` when the
    /// row is placed: transport, never a second stored copy.
    pub source: Option<RowSource>,
}
impl Row {
    pub fn new(kind: RowKind, line: Line) -> Self {
        Self {
            kind,
            line,
            links: Vec::new(),
            source: None,
        }
    }
    /// The row with where its text came from.
    pub fn sourced(mut self, source: RowSource) -> Self {
        self.source = Some(source);
        self
    }
    pub fn text(&self) -> String {
        self.line.text()
    }
}

/// One run of a row, and where its columns copy from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub style: Style,
    pub text: String,
    /// `None` for chrome: a gutter, a rule, padding, a mark of work going.
    pub slot: Option<Slot>,
}
impl Span {
    /// A run that is drawn only: chrome, or text whose source is the row.
    pub fn of(style: Style, text: impl Into<String>) -> Self {
        Self {
            style,
            text: text.into(),
            slot: None,
        }
    }
    /// A run whose columns are bytes of `row`'s drawn text.
    pub fn at(style: Style, text: impl Into<String>, row: &Arc<RowSource>, at: u32) -> Self {
        Self {
            style,
            text: text.into(),
            slot: Some(Slot {
                row: row.clone(),
                at,
            }),
        }
    }
    /// The same run cut to `from..to` of its own text, in `style`.
    fn part(&self, from: usize, to: usize, style: Style) -> Self {
        Self {
            style,
            text: self.text[from..to].to_owned(),
            slot: self.slot.as_ref().map(|slot| Slot {
                row: slot.row.clone(),
                at: slot.at + from as u32,
            }),
        }
    }
    /// Whether `text` continues this run: same style, same row, and a byte
    /// position that abuts it. A chrome run never absorbs a sourced one.
    pub(crate) fn joins(&self, style: Style, slot: Option<&Slot>) -> bool {
        if self.style != style {
            return false;
        }

        match (&self.slot, slot) {
            (None, None) => true,
            (Some(held), Some(next)) => {
                Arc::ptr_eq(&held.row, &next.row)
                    && next.at as usize == held.at as usize + self.text.len()
            }
            _ => false,
        }
    }
}

/// One terminal line, already escaped, as styled spans, on a ground.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Line {
    pub spans: Vec<Span>,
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
            spans: vec![Span::of(style, text)],
            paper: None,
            dim: false,
        }
    }
    /// Escaped parts, with ` · ` in the secondary style between them.
    pub fn parts(parts: impl IntoIterator<Item = (Style, String)>) -> Self {
        let mut line = Self::default();
        for (index, part) in parts.into_iter().enumerate() {
            if index > 0 {
                line.spans.push(Span::of(Style::Muted, " · "));
            }
            line.spans.push(Span::of(part.0, part.1));
        }
        line
    }
    /// Appends one span of text that is escaped already.
    pub fn and(mut self, style: Style, text: String) -> Self {
        self.spans.push(Span::of(style, text));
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
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }
    /// This row's text is its own source: a tool head, a notice, a fence's
    /// rows, a prompt. Every span is slotted against one row source.
    ///
    /// Chrome that must stay uncopyable is joined *after* owning: a row built
    /// from owned parts keeps its separator and its padding slotless.
    pub fn own(self, index: u32) -> Line {
        let row = Arc::new(RowSource::own(self.text()).at(index));
        let mut at = 0;
        let spans = self
            .spans
            .into_iter()
            .map(|span| {
                let held = Slot {
                    row: row.clone(),
                    at,
                };
                at += span.text.len() as u32;
                Span {
                    slot: Some(held),
                    ..span
                }
            })
            .collect();

        Line {
            spans,
            paper: self.paper,
            dim: self.dim,
        }
    }
    /// Trims the line to the longest prefix that fits in `width` columns.
    pub fn clip(mut self, width: usize) -> Self {
        let text = self.text();
        let end = clip_end(&text, width);
        let mut at = 0;
        for span in &mut self.spans {
            let keep = end.saturating_sub(at).min(span.text.len());
            at += span.text.len();
            span.text.truncate(keep);
        }
        self.spans.retain(|span| !span.text.is_empty());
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
    /// The display columns this screen row draws of `row`, when it is slotted
    /// from it: the inverse of `runs`, for a highlight. Columns snap out to
    /// whole display clusters, so no highlight ever halves one.
    pub fn columns_of(&self, row: &Arc<RowSource>, bytes: Range<u32>) -> Option<Range<usize>> {
        let (_, seams) = self.seams();
        let mut covered: Option<(usize, usize)> = None;
        let mut at = 0;
        for span in &self.spans {
            let end = at + span.text.len();
            if let Some(slot) = &span.slot
                && Arc::ptr_eq(&slot.row, row)
            {
                let base = slot.at as usize;
                let from = base.max(bytes.start as usize);
                let to = (base + span.text.len()).min(bytes.end as usize);
                if from < to {
                    let lo = at + (from - base);
                    let hi = at + (to - base);
                    covered = Some(match covered {
                        None => (lo, hi),
                        Some((first, last)) => (first.min(lo), last.max(hi)),
                    });
                }
            }
            at = end;
        }
        let (from, to) = covered?;

        Some(column_at(&seams, from)..column_at_end(&seams, to))
    }
    /// The slot at display column `column`, and the byte of its row's drawn
    /// text there. Chrome resolves forward to the text that follows it, and a
    /// column past the row's text to the last text it holds.
    pub fn source_at(&self, column: usize) -> Option<(&Arc<RowSource>, u32)> {
        let (_, seams) = self.seams();
        let byte = seam_from(&seams, column);
        let mut at = 0;
        let mut before = None;
        for span in &self.spans {
            let end = at + span.text.len();
            if let Some(slot) = &span.slot {
                if byte < end {
                    let from = byte.max(at).min(end);
                    return Some((&slot.row, slot.at + (from - at) as u32));
                }
                before = Some((&slot.row, slot.at + span.text.len() as u32));
            }
            at = end;
        }

        before
    }
    /// Reports the source runs of `columns` in order: each is one logical row
    /// and the bytes of its drawn text the columns show. Chrome between two
    /// runs is a gap, never text.
    pub fn runs(&self, columns: Range<usize>, mut each: impl FnMut(&Arc<RowSource>, Range<u32>)) {
        if columns.start >= columns.end {
            return;
        }
        let (_, seams) = self.seams();
        let from = seam_from(&seams, columns.start);
        let to = seam_to(&seams, columns.end);
        if from >= to {
            return;
        }

        let mut at = 0;
        for span in &self.spans {
            let end = at + span.text.len();
            let low = from.max(at);
            let high = to.min(end);
            if low < high
                && let Some(slot) = &span.slot
            {
                let base = slot.at + (low - at) as u32;
                each(&slot.row, base..base + (high - low) as u32);
            }
            at = end;
            if at >= to {
                break;
            }
        }
    }
    /// The logical row this screen row draws, and the bytes of its drawn text
    /// covered here, when every byte of it comes from one row. A screen row
    /// that draws several rows' columns, as a table row does, reports none:
    /// `runs` is the exact answer there.
    pub fn coverage(&self) -> Option<(u32, Range<u32>)> {
        let mut row: Option<&Arc<RowSource>> = None;
        let mut from = u32::MAX;
        let mut to = 0;
        for span in &self.spans {
            let Some(slot) = &span.slot else {
                continue;
            };
            match row {
                None => row = Some(&slot.row),
                Some(held) if Arc::ptr_eq(held, &slot.row) => {}
                Some(_) => return None,
            }
            from = from.min(slot.at);
            to = to.max(slot.at + span.text.len() as u32);
        }

        row.map(|row| (row.index, from..to))
    }
    /// The same row with `from_col..to_col` in `style`, split at display
    /// cluster seams so no cluster is ever halved.
    pub fn restyle(&self, from_col: usize, to_col: usize, style: Style) -> Line {
        if from_col >= to_col {
            return self.clone();
        }
        let (_, seams) = self.seams();
        let from = seam_from(&seams, from_col);
        let to = seam_to(&seams, to_col);
        if from >= to {
            return self.clone();
        }

        let mut spans = Vec::with_capacity(self.spans.len() + 2);
        let mut at = 0;
        for span in &self.spans {
            let end = at + span.text.len();
            let low = from.max(at);
            let high = to.min(end);
            if low >= high {
                spans.push(span.clone());
            } else {
                if at < low {
                    spans.push(span.part(0, low - at, span.style));
                }
                spans.push(span.part(low - at, high - at, style));
                if high < end {
                    spans.push(span.part(high - at, end - at, span.style));
                }
            }
            at = end;
        }

        Line {
            spans,
            paper: self.paper,
            dim: self.dim,
        }
    }
    /// The same row with `piece` floating over it from display column `at`:
    /// only the columns under the piece are covered. A wide cluster the piece
    /// covers in part shows as blanks where it is left.
    pub fn under(&self, piece: Line, at: usize) -> Line {
        let (text, seams) = self.seams();
        let end = at + columns(&piece.text());
        let width = seams.last().map_or(0, |seam| seam.column);

        // The bytes kept on each side of the piece, whole clusters only.
        let head = column_byte_before(&seams, at);
        let tail = match end < width {
            true => seam_to(&seams, end),
            false => text.len(),
        };
        let left = at - column_at(&seams, head).min(at);
        let right = column_at(&seams, tail).saturating_sub(end);

        let mut spans = Vec::with_capacity(self.spans.len() + piece.spans.len() + 2);
        let cut = |range: Range<usize>, spans: &mut Vec<Span>| {
            let mut from = 0;
            for span in &self.spans {
                let to = from + span.text.len();
                let low = range.start.max(from);
                let high = range.end.min(to);

                if low < high {
                    spans.push(span.part(low - from, high - from, span.style));
                }
                from = to;
            }
        };

        cut(0..head, &mut spans);
        if left > 0 {
            spans.push(Span::of(Style::Text, " ".repeat(left)));
        }
        spans.extend(piece.spans);
        if tail < text.len() {
            if right > 0 {
                spans.push(Span::of(Style::Text, " ".repeat(right)));
            }
            cut(tail..text.len(), &mut spans);
        }

        Line {
            spans,
            paper: self.paper,
            dim: self.dim,
        }
    }
    /// The same row with `from_col..to_col` on the selection ground.
    pub fn selected(&self, from_col: usize, to_col: usize) -> Line {
        self.restyle(from_col, to_col, Style::Selection)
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
        requested: Range<usize>,
        started: impl FnMut(usize, usize),
    ) -> (Vec<Line>, usize) {
        self.wrap_with(width, None, requested, started)
    }
    fn wrap_with(
        &self,
        width: usize,
        hang: Option<usize>,
        requested: Range<usize>,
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
                .scan(0, |at, span| {
                    let start = *at;
                    *at += span.text.len();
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
                // A continuation indent is drawn, not written: it carries no
                // slot, so joining the row back never repeats it.
                None => self.slice(0..indent).unslotted(),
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
    fn append_range(&self, row: &mut Line, range: Range<usize>, starts: &[usize]) {
        let first = starts
            .partition_point(|at| *at <= range.start)
            .saturating_sub(1);
        let mut at = starts.get(first).copied().unwrap_or(0);
        for span in self.spans.iter().skip(first) {
            let from = range.start.saturating_sub(at).min(span.text.len());
            let to = range.end.saturating_sub(at).min(span.text.len());
            if from < to {
                let text = &span.text[from..to];
                let slot = span.slot.as_ref().map(|slot| Slot {
                    row: slot.row.clone(),
                    at: slot.at + from as u32,
                });
                match row.spans.last_mut() {
                    Some(last) if last.joins(span.style, slot.as_ref()) => {
                        last.text.push_str(text);
                    }
                    _ => row.spans.push(Span {
                        style: span.style,
                        text: text.to_owned(),
                        slot,
                    }),
                }
            }
            at += span.text.len();
            if at >= range.end {
                break;
            }
        }
    }
    fn slice(&self, range: Range<usize>) -> Line {
        let mut out = Vec::new();
        let mut at = 0;
        for span in &self.spans {
            let from = range.start.saturating_sub(at).min(span.text.len());
            let to = range.end.saturating_sub(at).min(span.text.len());
            if from < to {
                let slot = span.slot.as_ref().map(|slot| Slot {
                    row: slot.row.clone(),
                    at: slot.at + from as u32,
                });
                out.push(Span {
                    style: span.style,
                    text: span.text[from..to].to_owned(),
                    slot,
                });
            }
            at += span.text.len();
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
    /// The same spans with no provenance: chrome, or a continuation indent
    /// that is drawn but was never written.
    fn unslotted(mut self) -> Line {
        for span in &mut self.spans {
            span.slot = None;
        }
        self
    }
    /// The row's whole text without a copy when it is one span.
    fn whole(&self) -> Cow<'_, str> {
        match self.spans.as_slice() {
            [] => Cow::Borrowed(""),
            [span] => Cow::Borrowed(span.text.as_str()),
            _ => Cow::Owned(self.text()),
        }
    }
    /// One walk over the row's whole text: each display cluster's first byte,
    /// with the column it starts at, and the row's end after the last.
    ///
    /// The walk is over the whole row, not over each span, because a span may
    /// start inside a cluster (`e` then `\u{301}`): columns follow the screen,
    /// which draws clusters whole.
    fn seams(&self) -> (Cow<'_, str>, Vec<Seam>) {
        let text = self.whole();
        let mut seams = Vec::new();
        let mut byte = 0;
        let mut column = 0;
        for cluster in crate::width::clusters(&text) {
            seams.push(Seam { byte, column });
            byte += cluster.len();
            column += columns(cluster);
        }
        seams.push(Seam { byte, column });

        (text, seams)
    }
}

/// One display cluster of a row: the byte it starts at, and the column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seam {
    byte: usize,
    column: usize,
}

/// The cluster a display column falls in: the last one starting at or before
/// it, with a zero-width cluster counted where it stands.
fn seam_at(seams: &[Seam], column: usize) -> usize {
    let last = seams.len().saturating_sub(1);
    let mut at = seams
        .partition_point(|seam| seam.column <= column)
        .saturating_sub(1);
    while at > 0 && seams[at - 1].column == seams[at].column {
        at -= 1;
    }

    at.min(last)
}
/// The byte a display column starts at, snapped down to its cluster.
fn seam_from(seams: &[Seam], column: usize) -> usize {
    seams[seam_at(seams, column)].byte
}
/// The byte a display column ends at, snapped up to its cluster: the first
/// seam at or after it, so a column inside a wide cluster ends after it.
fn seam_to(seams: &[Seam], column: usize) -> usize {
    let at = seams.partition_point(|seam| seam.column < column);

    seams[at.min(seams.len().saturating_sub(1))].byte
}
/// The byte the last whole cluster ending at or before a display column ends at.
fn column_byte_before(seams: &[Seam], column: usize) -> usize {
    let at = seams.partition_point(|seam| seam.column <= column);

    seams[at.saturating_sub(1)].byte
}
/// The column a byte starts at, snapped down to its cluster.
fn column_at(seams: &[Seam], byte: usize) -> usize {
    let last = seams.len().saturating_sub(1);
    let at = seams
        .partition_point(|seam| seam.byte <= byte)
        .saturating_sub(1);

    seams[at.min(last)].column
}
/// The column a byte ends at, snapped up to its cluster.
fn column_at_end(seams: &[Seam], byte: usize) -> usize {
    let last = seams.len().saturating_sub(1);
    let at = seams.partition_point(|seam| seam.byte < byte);

    seams[at.min(last)].column
}

/// Borrow unchanged display text; allocate only when the shared escape policy
/// needs to replace a control, tab or bidi character.
pub fn safe_borrowed(text: &str) -> std::borrow::Cow<'_, str> {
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
    while let Some(span) = line.spans.last_mut() {
        span.text.truncate(span.text.trim_end_matches(' ').len());
        if !span.text.is_empty() {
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
