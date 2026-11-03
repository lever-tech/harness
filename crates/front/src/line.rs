//! Terminal lines: escaped text, and the row a transcript holds before any
//! width is known.
use super::width::columns;
use lh_core::live::Level;
use lh_core::text;
use serde::{Deserialize, Serialize};

/// What a span is, which picks its color: the text to read, the user's own
/// words, with a secondary background through their last character, what
/// surrounds them, what needs attention, the session's name, which fills its
/// own background, the reply's own emphasis, in the foreground, set bold or
/// italic by the terminal, and a link's URL, in the accent, set clickable
/// where the terminal takes OSC 8.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Link {
    pub start: usize,
    pub end: usize,
    pub href: String,
    /// Large destinations are resolved from the same owner record on demand.
    pub target: Option<usize>,
}

/// The blank-row rule a row belongs to: the old two-valued kind, kept exactly
/// as it was. A change of `Spacing` sets a row apart with one blank row; rows
/// of one spacing, and calls, lists, fences and notes, never add one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Spacing {
    User,
    #[default]
    Text,
    /// A finished call, which sets itself apart from reply text and from a
    /// note, and folds with the calls beside it.
    Call,
}

/// The tool a call row names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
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
        /// Language/info bytes in the logical row, never a duplicate string.
        lang: std::ops::Range<usize>,
    },
    FenceBody,
    FenceClose,
    /// One row of a table: the grid draws the box, and a page a `<table>`.
    Table {
        header: bool,
        cells: Vec<Cell>,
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

/// A logical position in the owner's edit-aware display order. Hit ids are
/// deliberately absent: importing or expanding rows cannot change this origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    /// Canonical rank; the provisional sentinel crosses JSON as null, never
    /// as u64::MAX which a JavaScript Number would silently round.
    #[serde(with = "origin_rank")]
    pub index: u64,
    pub row: u64,
    /// Rendered UTF-8 byte seam within that logical row (not a hit id).
    pub part: u64,
    pub source: lh_core::projection::Source,
}
mod origin_rank {
    use serde::{Deserialize, Deserializer, Serializer};
    pub(super) fn serialize<S: Serializer>(index: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        if *index == u64::MAX {
            serializer.serialize_none()
        } else {
            serializer.serialize_some(index)
        }
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        Option::<u64>::deserialize(deserializer).map(|index| index.unwrap_or(u64::MAX))
    }
}
impl Origin {
    pub fn position(self) -> (u64, u64, u64) {
        (self.index, self.row, self.part)
    }
}

/// A retained slice of ONE logical row. Offsets are width-independent UTF-8
/// bytes. Tables count a one-byte cell boundary too, so even empty cells have
/// distinct, reloadable positions. No slice owns its evicted prefix/suffix.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Part {
    pub start: u64,
    pub end: u64,
    pub total: u64,
}

/// A table cell's retained source slice. Column identity and byte offsets do
/// not change when adjacent cells or pieces leave the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub column: usize,
    pub offset: usize,
    pub total: usize,
    pub line: Line,
    pub links: Vec<Link>,
}
impl From<Line> for Cell {
    fn from(line: Line) -> Self {
        let total = line.0.iter().map(|(_, text)| text.len()).sum();
        Self {
            column: 0,
            offset: 0,
            total,
            line,
            links: Vec::new(),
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
    pub origin: Option<Origin>,
    pub part: Part,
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
            origin: None,
            part: Part::default(),
            kind,
            line,
            links: Vec::new(),
            space: Spacing::Text,
        }
    }
    pub fn text(&self) -> String {
        self.line.text()
    }
    /// Allocated vector entries, charged separately from owned text capacity.
    pub fn metadata_bytes(&self) -> usize {
        let line = |line: &Line| line.0.capacity() * std::mem::size_of::<(Style, String)>();
        let links = |links: &Vec<Link>| links.capacity() * std::mem::size_of::<Link>();
        std::mem::size_of::<Self>()
            + line(&self.line)
            + links(&self.links)
            + match &self.kind {
                RowKind::Table { cells, .. } => {
                    cells.capacity() * std::mem::size_of::<Cell>()
                        + cells
                            .iter()
                            .map(|cell| line(&cell.line) + links(&cell.links))
                            .sum::<usize>()
                }
                _ => 0,
            }
    }
    /// The bytes this row holds, as the window budget counts them.
    pub fn bytes(&self) -> usize {
        let line = |line: &Line| {
            line.0
                .iter()
                .map(|(_, text)| text.capacity())
                .sum::<usize>()
        };
        let kind = match &self.kind {
            RowKind::Table { cells, .. } => cells
                .iter()
                .map(|cell| {
                    line(&cell.line)
                        + cell
                            .links
                            .iter()
                            .map(|link| link.href.capacity())
                            .sum::<usize>()
                })
                .sum(),
            RowKind::List { marker, .. } => marker.capacity(),

            RowKind::Call { artifact, .. } => artifact.as_ref().map_or(0, String::capacity),
            _ => 0,
        };
        line(&self.line)
            + kind
            + self
                .links
                .iter()
                .map(|link| link.href.capacity())
                .sum::<usize>()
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
        let text = self.text();
        let end = clip_end(&text, width);
        let mut at = 0;
        for (_, text) in &mut self.0 {
            let keep = end.saturating_sub(at).min(text.len());
            at += text.len();
            text.truncate(keep);
        }
        self.0.retain(|(_, text)| !text.is_empty());
        self
    }
    pub fn wrap(&self, width: usize) -> Vec<Line> {
        self.wrap_range(width, 0..usize::MAX, |_, _| {}).0
    }
    /// Full-layout callers collect every start. Viewport and copy callers
    /// keep sparse source/selected-row geometry through `wrap_range` below.
    pub(crate) fn wrap_map(&self, width: usize) -> (Vec<Line>, Vec<usize>) {
        let mut starts = Vec::new();
        let (rows, _) = self.wrap_range(width, 0..usize::MAX, |_, byte| starts.push(byte));
        (rows, starts)
    }
    /// Count every screen row, but own styled Lines only in `requested`.
    /// Report source starts as they are crossed, without retaining a dense
    /// per-wrap vector. Gaps, hanging indent and cross-span display clusters
    /// follow this one policy for full, measured and viewport projections.
    pub(crate) fn wrap_range(
        &self,
        width: usize,
        requested: std::ops::Range<usize>,
        mut started: impl FnMut(usize, usize),
    ) -> (Vec<Line>, usize) {
        let text = self.text();
        let width = width.max(1);
        let leading = text.bytes().take_while(|b| *b == b' ').count();
        // An overwide leading gap is omitted, not rendered at source byte 0.
        // Exact-width gaps retain their existing row policy, including blanks.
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
        let tree = stem(&text).filter(|stem| columns(stem) < width);
        let indent = match tree {
            Some(stem) => columns(stem),
            None if leading < width => leading,
            None => 0,
        };
        let style = self.0.first().map_or(Style::Plain, |(style, _)| *style);
        let spans: Vec<usize> = if requested.is_empty() {
            Vec::new()
        } else {
            self.0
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
        let mut current = requested.contains(&0).then(|| Line(Vec::new()));
        let mut next = |current: &mut Option<Line>, byte| {
            if let Some(line) = current.take() {
                rows.push(line);
            }
            index += 1;
            started(index, byte);
            *current = requested.contains(&index).then(|| match tree {
                Some(stem) => Line::raw(style, stem.into()),
                None => self.slice(0..indent),
            });
        };
        let mut used = 0;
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
                    overflow_gap = used > indent;
                }
            } else {
                if (overflow_gap || used + cells > width) && used > indent {
                    if let Some(line) = &mut current {
                        trim_gap(line);
                    }
                    next(&mut current, at);
                    used = indent;
                }
                overflow_gap = false;
                let mut from = at;
                for cluster in crate::width::clusters(word) {
                    let cells = columns(cluster);
                    if used + cells > width && used > indent {
                        next(&mut current, from);
                        used = indent;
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
        for (style, text) in self.0.iter().skip(first) {
            let from = range.start.saturating_sub(at).min(text.len());
            let to = range.end.saturating_sub(at).min(text.len());
            if from < to {
                match row.0.last_mut() {
                    Some((last, run)) if last == style => run.push_str(&text[from..to]),
                    _ => row.0.push((*style, text[from..to].to_owned())),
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
        for (style, text) in &self.0 {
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
        Line(out)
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
    while let Some((_, text)) = line.0.last_mut() {
        text.truncate(text.trim_end_matches(' ').len());
        if !text.is_empty() {
            break;
        }
        line.0.pop();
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
pub fn clip(text: &str, width: usize) -> String {
    text[..clip_end(text, width)].to_owned()
}
/// Token counts: `850`, `1k`, `1.1k`, `12k`, `1200k`. One decimal below
/// 10k, none from there, and never a trailing `.0`. Never millions: a context
/// that big still moves in steps of 1k.
/// What a tree item's wrapped rows hang from: the stem goes on under a
/// branch, and the last item's rows hang clear, both under the item's text,
/// two columns past the glyph.
pub(crate) fn stem(text: &str) -> Option<&'static str> {
    if text.starts_with(" ├ ") {
        Some(" │   ")
    } else if text.starts_with(" └ ") {
        Some("     ")
    } else {
        None
    }
}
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

/// Where a row's trailing gap begins: its byte and how many cell marks the
/// row holds, so a word that does not fit takes the gap with it.
type Gap = (usize, usize);

/// One rendered prompt row and the source offsets of its atomic display cells.
/// Empty rows retain their start too: a newline is a caret position, not a cell.
struct Wrapped {
    text: String,
    marks: Vec<(usize, usize, usize)>,
    start: usize,
    end: usize,
}
impl Wrapped {
    fn new(text: String, start: usize) -> Self {
        Self {
            text,
            marks: Vec::new(),
            start,
            end: start,
        }
    }
    /// Reuse one row's text and cell scratch throughout the walk.
    fn reset(&mut self, prefix: &str, start: usize) {
        self.text.clear();
        self.text.push_str(prefix);
        self.marks.clear();
        self.start = start;
        self.end = start;
    }
    /// Where the gap this row ends with begins.
    fn gap(&self) -> Gap {
        (self.text.len(), self.marks.len())
    }
    /// Drop the gap this row ends with, retaining its source-side caret seam.
    fn cut(&mut self, (bytes, marks): Gap) {
        if let Some(&(offset, _, _)) = self.marks.get(marks) {
            self.end = offset;
        }
        self.text.truncate(bytes);
        self.marks.truncate(marks);
    }
    fn column(&self, at: usize) -> usize {
        let mut cursor = self
            .marks
            .first()
            .map_or_else(|| columns(&self.text), |m| m.1);
        for &(offset, column, cells) in &self.marks {
            if offset == at {
                return column;
            }
            if offset > at {
                break;
            }
            cursor = column + cells;
        }
        cursor
    }
}

/// One layout for drawing, counting, caret placement and native vertical
/// movement. Only one reusable row of scratch is held, never all offscreen
/// rows or their cell maps. The next source start identifies soft-wrap seams.
fn walk_layout(
    text: &str,
    prefix: &str,
    hang: &str,
    width: usize,
    mut visit: impl FnMut(usize, &Wrapped, Option<usize>),
) {
    let width = width.max(1);
    let hang_width = columns(hang);
    let mut row = Wrapped::new(String::from(prefix), 0);
    let mut rank = 0;
    let mut used = columns(prefix);
    let mut gap: Option<Gap> = None;
    let mut cell = String::new();
    for (index, cluster) in crate::width::clusters(text).scan(0, |at, cluster| {
        let index = *at;
        *at += cluster.len();
        Some((index, cluster))
    }) {
        let ch = cluster.chars().next().unwrap();
        if ch == '\n' {
            let start = index + cluster.len();
            visit(rank, &row, Some(start));
            rank += 1;
            row.reset(hang, start);
            used = hang_width;
            gap = None;
            continue;
        }
        // Match wrap_range's whole-word preflight, only after a source gap
        // with preceding content. Leading gaps must not create empty rows.
        if ch != ' '
            && let Some(before_word) = gap.filter(|(_, marks)| *marks > 0)
        {
            let mut remaining = width.saturating_sub(used);
            let overflow = crate::width::clusters(&text[index..])
                .take_while(|part| !matches!(part.chars().next(), Some(' ' | '\n')))
                .any(|part| {
                    cell.clear();
                    for ch in part.chars() {
                        shown(ch, &mut cell);
                    }
                    let cells = columns(&cell);
                    if cells > remaining {
                        return true;
                    }
                    remaining -= cells;
                    false
                });
            if overflow {
                row.cut(before_word);
                visit(rank, &row, Some(index));
                rank += 1;
                row.reset(hang, index);
                used = hang_width;
                gap = None;
            }
        }
        cell.clear();
        for ch in cluster.chars() {
            shown(ch, &mut cell);
        }
        let cells = columns(&cell);
        if ch == ' ' {
            if used + cells > width {
                continue;
            }
            if gap.is_none() {
                gap = Some(row.gap());
            }
        } else if used + cells > width && used > hang_width {
            if let Some(gap) = gap.take() {
                row.cut(gap);
            }
            visit(rank, &row, Some(index));
            rank += 1;
            row.reset(hang, index);
            used = hang_width;
        }
        if ch != ' ' {
            gap = None;
        }
        row.marks.push((index, used, cells));
        row.end = index + cluster.len();
        row.text.push_str(&cell);
        used += cells;
    }
    visit(rank, &row, None);
}

/// Count every row and locate the caret, owning rendered strings only in the
/// requested range. An empty range measures without retaining rendered rows.
pub(crate) fn layout_range(
    text: &str,
    prefix: &str,
    hang: &str,
    width: usize,
    at: usize,
    requested: std::ops::Range<usize>,
) -> (Vec<String>, usize, usize, usize) {
    let mut rows = Vec::new();
    let mut position = (0, 0);
    let mut total = 0;
    walk_layout(text, prefix, hang, width, |rank, row, _| {
        total = rank + 1;
        if row.start <= at {
            position = (rank, row.column(at));
        }
        if requested.contains(&rank) {
            rows.push(row.text.clone());
        }
    });
    (rows, position.0, position.1, total)
}

/// Adjacent rendered row at the current display column, clamped to a whole
/// display cell. Only leaving the first/last rendered row reaches history.
pub(crate) fn vertical(text: &str, width: usize, at: usize, down: bool) -> Option<usize> {
    let (_, current, column, total) = layout_range(text, "", "", width, at, 0..0);
    let target = if down {
        (current + 1 < total).then_some(current + 1)?
    } else {
        current.checked_sub(1)?
    };
    let mut found = None;
    walk_layout(text, "", "", width, |rank, row, next| {
        if rank != target {
            return;
        }
        let mut offset = row.start;
        for &(at, cell, _) in &row.marks {
            if cell > column {
                break;
            }
            offset = at;
        }
        // A soft-wrap seam belongs to the next row; never choose it as the
        // end of the previous row and leave the caret where it was.
        if next.is_none_or(|start| row.end < start) && row.column(row.end) <= column {
            offset = row.end;
        }
        found = Some(offset);
    });
    found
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
    let (rows, row, column, _) = layout_range(text, prefix, hang, width, at, 0..usize::MAX);
    (rows, row, column)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Range;

    fn texts(lines: &[Line]) -> Vec<String> {
        lines.iter().map(Line::text).collect()
    }

    /// `line.wrap_range` over `requested`, with the row starts it measured,
    /// which must be every row's start whatever was requested.
    fn ranged(
        line: &Line,
        width: usize,
        requested: Range<usize>,
        starts: &[usize],
    ) -> (Vec<Line>, usize) {
        let mut measured = Vec::new();
        let shown = line.wrap_range(width, requested, |index, byte| measured.push((index, byte)));
        assert_eq!(
            measured,
            starts.iter().copied().enumerate().collect::<Vec<_>>()
        );
        shown
    }

    /// The caret row, column and row total of a layout that retains no rows.
    fn counted(
        text: &str,
        prefix: &str,
        hang: &str,
        width: usize,
        at: usize,
    ) -> (usize, usize, usize) {
        let (empty, row, column, total) = layout_range(text, prefix, hang, width, at, 0..0);
        assert_eq!(empty.capacity(), 0);
        (row, column, total)
    }

    /// Walks the layout, checking ranks run in order; returns how many rows.
    fn walked(text: &str, width: usize, mut check: impl FnMut(usize, &Wrapped)) -> usize {
        let mut visited = 0;
        walk_layout(text, "", "", width, |rank, row, _| {
            assert_eq!(rank, visited);
            check(rank, row);
            visited += 1;
        });
        visited
    }

    #[test]
    fn a_tree_items_wrapped_rows_keep_the_stem_under_its_text() {
        let item = |glyph: &str| {
            Line::raw(Style::Secondary, glyph.into()).and(Style::Plain, "$ aaa bbb ccc".into())
        };
        let rows = |line: Line| line.wrap(10).iter().map(Line::text).collect::<Vec<_>>();
        assert_eq!(rows(item(" ├ ")), [" ├ $ aaa", " │   bbb", " │   ccc"]);
        assert_eq!(rows(item(" └ ")), [" └ $ aaa", "     bbb", "     ccc"]);
        // The stem keeps the glyph's style.
        assert_eq!(
            item(" ├ ").wrap(10)[1].0[0],
            (Style::Secondary, " │   ".into())
        );
        // Too narrow for a stem, the row wraps as any other.
        let narrow: Vec<_> = item(" ├ ").wrap(5).iter().map(Line::text).collect();
        assert!(
            narrow.iter().all(|row| !row.starts_with(" │   ")),
            "{narrow:?}"
        );
    }

    #[test]
    fn unchanged_display_text_is_borrowed_and_escapes_stay_exact() {
        use std::borrow::Cow;
        for text in ["", "dense visible row é😀", "e\u{301} 中", "| **cell** |"] {
            let shown = safe_borrowed(text);
            assert!(matches!(shown, Cow::Borrowed(_)));
            assert_eq!(shown.as_ptr(), text.as_ptr());
            assert_eq!(shown, text);
        }
        for (raw, expected) in [
            ("a\tb", "a    b"),
            ("a\x1bb", "a\\u{1b}b"),
            ("a\r\nb", "a\\u{d}\\u{a}b"),
            ("a\u{202e}b", "a\\u{202e}b"),
            ("\0", "\\u{0}"),
        ] {
            let shown = safe_borrowed(raw);
            assert!(matches!(shown, Cow::Owned(_)));
            assert_eq!(shown, expected);
        }
    }

    #[test]
    fn wrap_ranges_share_gap_indent_cluster_and_style_policy() {
        let cluster = Line::raw(Style::Accent, "e".into()).and(Style::Bold, "\u{301}x".into());
        let plain = |text| Line::new(Style::Plain, text);
        // Rows are `|`-separated, and row starts space-separated.
        let mut cases = vec![(cluster, 1, "e\u{301}|x", "0 3")];
        for (text, width, rows, starts) in [
            ("ab    cd", 4, "ab|cd", "0 6"),
            ("ab    cd ef", 4, "ab|cd|ef", "0 6 9"),
            ("ab  cd ef", 4, "ab|cd|ef", "0 4 7"),
            ("  ab    cd ef", 4, "  ab|  cd|  ef", "0 8 11"),
            ("  ab    ", 4, "  ab", "0"),
            ("  ab cd ef", 5, "  ab|  cd|  ef", "0 5 8"),
            ("     ab cd", 4, "ab|cd", "5 8"),
            ("    ab cd", 4, "|ab|cd", "0 4 7"),
            ("  a b", 0, "a|b", "2 4"),
            ("  a b", 1, "a|b", "2 4"),
            (" a b", 0, "|a|b", "0 1 3"),
            ("   ", 4, "   ", "0"),
            ("    ", 4, "    ", "0"),
            ("     ", 4, "", "5"),
            (" ", 0, " ", "0"),
            ("  ", 1, "", "2"),
            ("", 0, "", "0"),
        ] {
            cases.push((plain(text), width, rows, starts));
        }
        for (line, width, rows, starts) in cases {
            let starts: Vec<usize> = starts.split(' ').map(|s| s.parse().unwrap()).collect();
            let (full, positions) = line.wrap_map(width);
            assert_eq!(texts(&full), rows.split('|').collect::<Vec<_>>());
            assert_eq!(positions, starts);
            for from in 0..=full.len() + 1 {
                for end in from..=full.len() + 1 {
                    let (visible, height) = ranged(&line, width, from..end, &starts);
                    assert_eq!(height, full.len());
                    assert_eq!(visible, full[from.min(height)..end.min(height)]);
                }
            }
        }
    }

    #[test]
    fn overflowing_gaps_keep_styles_at_hanging_indent_and_cluster_boundaries() {
        let raw = |style, text: &str| Line::raw(style, text.into());
        for (line, width, expected, starts) in [
            (
                raw(Style::Accent, "ab ")
                    .and(Style::Bold, "   c".into())
                    .and(Style::Italic, "d ef".into()),
                4,
                [
                    raw(Style::Accent, "ab"),
                    raw(Style::Bold, "c").and(Style::Italic, "d".into()),
                    raw(Style::Italic, "ef"),
                ],
                [0, 6, 9],
            ),
            (
                raw(Style::Plain, "  ")
                    .and(Style::Accent, "e".into())
                    .and(Style::Bold, "\u{301}    x ".into())
                    .and(Style::Italic, "y".into()),
                3,
                [
                    raw(Style::Plain, "  ")
                        .and(Style::Accent, "e".into())
                        .and(Style::Bold, "\u{301}".into()),
                    raw(Style::Plain, "  ").and(Style::Bold, "x".into()),
                    raw(Style::Plain, "  ").and(Style::Italic, "y".into()),
                ],
                [0, 9, 11],
            ),
            (
                raw(Style::Secondary, "  ")
                    .and(Style::Accent, "   e".into())
                    .and(Style::Bold, "\u{301} x ".into())
                    .and(Style::Italic, "y".into()),
                1,
                [
                    raw(Style::Accent, "e").and(Style::Bold, "\u{301}".into()),
                    raw(Style::Bold, "x"),
                    raw(Style::Italic, "y"),
                ],
                [5, 9, 11],
            ),
        ] {
            let (full, positions) = line.wrap_map(width);
            assert_eq!(full, expected);
            assert_eq!(positions, starts);
            for requested in [0..0, 0..1, 1..2, 2..3, 0..3] {
                let (visible, height) = ranged(&line, width, requested.clone(), &starts);
                assert_eq!(height, 3);
                assert_eq!(visible, expected[requested]);
            }
        }
    }

    #[test]
    fn counting_a_long_word_owns_no_wrapped_lines() {
        let line = Line::new(Style::Plain, &"x".repeat(64 * 1024));
        let mut count = 0;
        let (measured, height) = line.wrap_range(1, 0..0, |index, byte| {
            assert_eq!(index, count);
            assert_eq!(byte, count);
            count += 1;
        });
        assert_eq!(height, 64 * 1024);
        assert_eq!(count, height);
        assert_eq!(measured.capacity(), 0);
        let (visible, height) = line.wrap_range(1, 32768..32788, |_, _| {});
        assert_eq!(height, count);
        assert_eq!(visible.len(), 20);
        assert!(visible.iter().all(|line| line.text() == "x"));
    }

    #[test]
    fn clipping_counts_scalars_keeps_styles_and_complete_clusters() {
        let raw = |style, text: &str| Line::raw(style, text.into());
        let scalars = raw(Style::Accent, "中").and(Style::Plain, "e\u{301}\u{17d8}x".into());
        let shell = raw(Style::Accent, "$ ").and(Style::Plain, "ls -la".into());
        let split = raw(Style::Plain, "♥").and(Style::Bold, "\u{fe0f}x".into());
        for (line, width, expected) in [
            (
                &scalars,
                3,
                raw(Style::Accent, "中").and(Style::Plain, "e\u{301}".into()),
            ),
            (
                &scalars,
                6,
                raw(Style::Accent, "中").and(Style::Plain, "e\u{301}\u{17d8}".into()),
            ),
            (
                &shell,
                4,
                raw(Style::Accent, "$ ").and(Style::Plain, "ls".into()),
            ),
            (&shell, 1, raw(Style::Accent, "$")),
            (&shell, 20, shell.clone()),
        ] {
            assert_eq!(line.clone().clip(width), expected);
        }
        assert_eq!(split.clone().clip(1).text(), "");
        assert_eq!(split.clip(2).text(), "♥\u{fe0f}");
        for (text, width, expected) in [
            ("中a", 1, ""),
            ("中a", 2, "中"),
            ("👩\u{200d}💻x", 2, "👩\u{200d}💻"),
            ("♥\u{fe0f}x", 1, ""),
        ] {
            assert_eq!(clip(text, width), expected);
        }
    }

    #[test]
    fn prompt_range_and_measurement_match_literal_rows_and_full_layout() {
        for (text, prefix, hang, width, expected) in [
            ("", "", "", 0, vec![""]),
            ("a\n\nb\n", "", "", 3, vec!["a", "", "b", ""]),
            ("ab    cd", "", "", 4, vec!["ab", "cd"]),
            ("a\tb", "", "", 5, vec!["a    ", "b"]),
            ("a\x1bb", "", "", 7, vec!["a\\u{1b}", "b"]),
            ("e\u{301}x", "", "", 1, vec!["e\u{301}", "x"]),
            ("👩🏽\u{200d}💻x", "", "", 2, vec!["👩🏽\u{200d}💻", "x"]),
            ("لاx", "", "", 1, vec!["لا", "x"]),
            ("\u{17d8}a", "", "", 1, vec!["\u{17d8}", "a"]),
            ("a\u{ad}b", "", "", 2, vec!["a\u{ad}b"]),
            ("abcd", "? ", "  ", 3, vec!["? a", "  b", "  c", "  d"]),
        ] {
            for at in (0..=text.len()).filter(|at| text.is_char_boundary(*at)) {
                let (full, row, column) = layout(text, prefix, hang, width, at);
                assert_eq!(full, expected);
                let total = full.len();
                assert_eq!(counted(text, prefix, hang, width, at), (row, column, total));
                for from in 0..=total + 1 {
                    for end in from..=total + 1 {
                        let (shown, range_row, range_column, height) =
                            layout_range(text, prefix, hang, width, at, from..end);
                        assert_eq!(height, total);
                        assert_eq!((range_row, range_column), (row, column));
                        assert_eq!(shown, full[from.min(total)..end.min(total)]);
                    }
                }
            }
        }
    }

    #[test]
    fn whole_words_wrap_before_the_approval_edge_with_exact_source_seams() {
        let (rows, ..) = layout("echo 世界\nsecond line that is long", "? ", "  ", 20, 0);
        assert_eq!(rows, ["? echo 世界", "  second line that", "  is long"]);
        let text = "second line that is long";
        for (at, expected) in [
            (0, (0, 2)),
            (6, (0, 8)),
            (16, (0, 18)),
            (17, (1, 2)),
            (18, (1, 3)),
            (19, (1, 4)),
            (24, (1, 9)),
        ] {
            let (rows, row, column) = layout(text, "  ", "  ", 20, at);
            assert_eq!(rows, ["  second line that", "  is long"]);
            assert_eq!((row, column), expected, "caret at {at}");
        }
        let styled = Line::new(Style::Plain, "  second line that is long");
        assert_eq!(texts(&styled.wrap(20)), ["  second line that", "  is long"]);
        let (shown, row, column, total) = layout_range(text, "  ", "  ", 20, 18, 1..2);
        assert_eq!(shown, ["  is long"]);
        assert_eq!((row, column, total), (1, 3, 2));
        assert_eq!(counted(text, "  ", "  ", 20, 17), (1, 2, 2));
        let mut seams = Vec::new();
        walk_layout(text, "  ", "  ", 20, |rank, row, next| {
            seams.push((row.start, row.end, next));
            let (first, last) = [((0, 2, 1), (15, 17, 1)), ((17, 2, 1), (23, 8, 1))][rank];
            assert_eq!(row.marks.first(), Some(&first));
            assert_eq!(row.marks.last(), Some(&last));
        });
        assert_eq!(seams, [(0, 16, Some(17)), (17, 24, None)]);
    }

    #[test]
    fn vertical_motion_uses_visual_rows_and_real_source_seams() {
        let seams = "  second line that is long";
        let (rows, row, column) = layout(seams, "", "", 20, 19);
        assert_eq!(rows, ["  second line that", "is long"]);
        assert_eq!((row, column), (1, 0));
        for (text, width, at, down, expected) in [
            (seams, 20, 0, true, Some(19)),
            (seams, 20, 19, false, Some(0)),
            (seams, 20, 18, true, Some(26)),
            (seams, 20, 26, false, Some(7)),
            (seams, 20, 18, false, None),
            (seams, 20, 19, true, None),
            ("abcdef", 3, 5, false, Some(2)),
            ("abcdef", 3, 2, true, Some(5)),
            ("abcdef", 3, 2, false, None),
            ("abcdef", 3, 5, true, None),
            ("ab cd", 3, 5, false, Some(2)),
            ("ab cd", 3, 2, true, Some(5)),
            ("a\n\nbc", 3, 4, false, Some(2)),
            ("a\n\nbc", 3, 2, true, Some(3)),
        ] {
            assert_eq!(
                vertical(text, width, at, down),
                expected,
                "{text:?} {at} {down}"
            );
        }
    }

    #[test]
    fn word_preflight_uses_escaped_cluster_widths_and_preserves_first_words() {
        for (text, prefix, hang, width, expected) in [
            ("aa e\u{301}x", "", "", 4, vec!["aa", "e\u{301}x"]),
            ("a 中b", "", "", 4, vec!["a", "中b"]),
            ("a 👩🏽\u{200d}💻x", "", "", 4, vec!["a", "👩🏽\u{200d}💻x"]),
            ("a \tb", "", "", 6, vec!["a", "    b"]),
            ("a \x1bb", "", "", 8, vec!["a", "\\u{1b}b"]),
            ("x \u{17d8}a", "", "", 2, vec!["x", "\u{17d8}", "a"]),
            ("abcdefgh", "", "", 4, vec!["abcd", "efgh"]),
            ("ab cdefgh", "", "", 4, vec!["ab", "cdef", "gh"]),
            ("  abc", "", "", 4, vec!["  ab", "c"]),
            // The hang starts every row after the first, at its own width.
            ("abcd", "? ", "  ", 3, vec!["? a", "  b", "  c", "  d"]),
            // A control character becomes several columns of text, and a tab
            // four spaces.
            ("a\x1b\tb", "", "", 80, vec!["a\\u{1b}    b"]),
            // Wrapped rows start at the left when there is no hang.
            ("abcd", "\u{203a} ", "", 3, vec!["\u{203a} a", "bcd"]),
        ] {
            let (rows, ..) = layout(text, prefix, hang, width, 0);
            assert_eq!(rows, expected, "{text:?} at width {width}");
        }
        for (text, prefix, width, at, expected) in [
            ("aa e\u{301}x", "", 4, 3, (1, 0)),
            ("aa e\u{301}x", "", 4, 6, (1, 1)),
            ("aa e\u{301}x", "", 4, 7, (1, 2)),
            // New rows start at the left too.
            ("ab\ncd", "\u{203a} ", 4, 4, (1, 1)),
        ] {
            let (_, row, column) = layout(text, prefix, "", width, at);
            assert_eq!((row, column), expected, "{text:?} at {at}");
        }
        let (rows, ..) = layout("ab\ncd", "\u{203a} ", "", 4, 4);
        assert_eq!(rows, ["\u{203a} ab", "cd"]);
    }

    #[test]
    fn word_preflight_keeps_large_hidden_layouts_in_one_row_of_scratch() {
        let text = "aa bb ".repeat(4096);
        let visited = walked(&text, 4, |rank, row| {
            assert_eq!(row.start, rank * 3);
            let expected = match rank {
                8191 => "bb ",
                _ if rank.is_multiple_of(2) => "aa",
                _ => "bb",
            };
            assert_eq!(row.text, expected);
            assert!(row.marks.len() <= 3);
        });
        assert_eq!(visited, 8192);
        let text = format!("a {}", "x".repeat(262_142));
        let visited = walked(&text, 16, |rank, row| {
            let expected = match rank {
                0 => "a",
                16_384 => "xxxxxxxxxxxxxx",
                _ => "xxxxxxxxxxxxxxxx",
            };
            assert_eq!(row.text, expected);
            assert!(row.marks.len() <= 16);
        });
        assert_eq!(visited, 16_385);
        assert_eq!(counted(&text, "", "", 16, text.len()), (16_384, 14, 16_385));
    }

    #[test]
    fn prompt_newline_boundary_counts_without_retaining_hidden_rows() {
        let text = "\n".repeat(262_144);
        assert_eq!(crate::prompt::INPUT_LIMIT, 262_144);
        for width in [0, 1, 80] {
            for at in [0, 131_072, 262_144] {
                assert_eq!(counted(&text, "", "", width, at), (at, 0, 262_145));
            }
            let (shown, row, column, total) =
                layout_range(&text, "", "", width, 262_144, 131_070..131_077);
            assert_eq!((row, column, total), (262_144, 0, 262_145));
            assert_eq!(shown, [""; 7]);
        }
        let visited = walked(&text, 1, |_, row| {
            assert!(row.text.is_empty());
            assert!(row.marks.is_empty());
        });
        assert_eq!(visited, 262_145);
        assert_eq!(vertical(&text, 1, 0, false), None);
        assert_eq!(vertical(&text, 1, 0, true), Some(1));
        assert_eq!(vertical(&text, 1, 262_144, false), Some(262_143));
        assert_eq!(vertical(&text, 1, 262_144, true), None);
    }

    #[test]
    fn narrow_prompt_reuses_one_cell_map_and_retains_only_requested_rows() {
        let text = "x".repeat(262_144);
        let visited = walked(&text, 1, |_, row| {
            assert_eq!(row.text, "x");
            assert_eq!(row.marks.len(), 1);
        });
        assert_eq!(visited, 262_144);
        assert_eq!(counted(&text, "", "", 1, text.len()), (262_143, 1, 262_144));
        let (shown, ..) = layout_range(&text, "", "", 1, text.len(), 131_070..131_077);
        assert_eq!(shown, ["x"; 7]);
        assert_eq!(vertical(&text, 1, 262_144, false), Some(262_142));
        assert_eq!(vertical(&text, 1, 262_144, true), None);
    }

    #[test]
    fn caret_positions_keep_empty_and_trailing_prompt_rows() {
        for (at, expected) in [
            (0, (0, 0)),
            (1, (0, 1)),
            (2, (1, 0)),
            (3, (2, 0)),
            (4, (2, 1)),
            (5, (3, 0)),
        ] {
            let (rows, row, column) = layout("a\n\nb\n", "", "", 3, at);
            assert_eq!(rows, ["a", "", "b", ""]);
            assert_eq!((row, column), expected);
        }
    }

    #[test]
    fn vertical_motion_never_lands_inside_a_display_cluster_or_tab() {
        for (atom, cells) in [
            ("é", 1),
            ("中", 2),
            ("e\u{301}", 1),
            ("👩🏽\u{200d}💻", 2),
            ("لا", 1),
            ("\t", 4),
        ] {
            let text = format!("a{atom}b");
            assert_eq!(vertical(&text, cells + 1, text.len(), false), Some(1));
            assert_eq!(vertical(&text, cells + 1, 1, true), Some(text.len()));
            let (_, row, column) = layout(&text, "", "", cells + 1, 1);
            assert_eq!((row, column), (0, 1));
        }
    }

    #[test]
    fn ordinary_joined_letters_wrap_clip_and_place_the_cursor_independently() {
        let text = "a\u{200d}b\u{200d}c";
        let styled = Line::raw(Style::Accent, "a".into())
            .and(Style::Bold, "\u{200d}b".into())
            .and(Style::Plain, "\u{200d}c".into());
        for (width, expected) in [(1, "a\u{200d}"), (2, "a\u{200d}b\u{200d}"), (3, text)] {
            assert_eq!(clip(text, width), expected);
            assert_eq!(styled.clone().clip(width).text(), expected);
            let rows = styled.wrap(width);
            assert_eq!(rows.iter().map(Line::text).collect::<String>(), text);
            assert!(rows.iter().all(|row| columns(&row.text()) <= width));
        }
        for (at, expected) in [(0, (0, 0)), (4, (1, 0)), (8, (2, 0)), (9, (2, 1))] {
            let (rows, row, column) = layout(text, "", "", 1, at);
            assert_eq!(rows, ["a\u{200d}", "b\u{200d}", "c"]);
            assert_eq!((row, column), expected);
        }
    }

    #[test]
    fn supported_display_clusters_wrap_whole_even_across_style_runs() {
        for (atom, width) in [
            ("e\u{301}", 1),
            ("♥\u{fe0f}", 2),
            ("👩🏽\u{200d}💻", 2),
            ("👨\u{200d}👩\u{200d}👧\u{200d}👦", 2),
            ("🇫🇷", 2),
            ("각", 2),
            ("لا", 1),
            ("ل\u{65f}\u{65e}أ", 1),
            ("ꓹꓼ", 1),
            ("ក\u{17d2}ក", 1),
            ("ⵏ⵿ⴾ", 1),
            ("א\u{200d}ל", 1),
            ("\u{1a15}\u{1a17}\u{200d}\u{1a10}", 1),
            ("\u{10c32}\u{200d}\u{10c03}", 1),
            ("\u{16d63}\u{16d67}\u{16d67}", 1),
        ] {
            let split = atom.chars().next().unwrap().len_utf8();
            let line = Line::raw(Style::Accent, atom[..split].into())
                .and(Style::Bold, format!("{}x", &atom[split..]));
            assert_eq!(line.clone().clip(width).text(), atom);
            assert_eq!(texts(&line.wrap(width)), [atom, "x"]);
            let (rows, row, column) = layout(&format!("{atom}x"), "", "", width, atom.len());
            assert_eq!(rows, [atom, "x"]);
            assert_eq!((row, column), (1, 0));
            let text = format!("x{atom}y");
            assert_eq!(
                texts(&Line::new(Style::Plain, &text).wrap(width)),
                ["x", atom, "y"]
            );
            for (at, expected) in [
                (0, (0, 0)),
                (1, (1, 0)),
                (1 + atom.len(), (2, 0)),
                (text.len(), (2, 1)),
            ] {
                let (rows, row, column) = layout(&text, "", "", width, at);
                assert_eq!(rows, ["x", atom, "y"]);
                assert_eq!((row, column), expected);
            }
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
        assert_eq!(texts(&rows), ["$ ls -la", "file", "done"]);
        assert_eq!(rows[0].0[0], (Style::Accent, "$ ".into()));
        assert_eq!(rows[1].0, [(Style::Plain, "file".into())]);
        assert_eq!(rows[2].0, [(Style::Bold, "done".into())]);
        // What already fits is the line itself; no text is one blank row.
        assert_eq!(line.wrap(80), std::slice::from_ref(&line));
        assert_eq!(Line(Vec::new()).wrap(10), [Line(Vec::new())]);
        let wrapped = |style, text: &str, width| texts(&Line::raw(style, text.into()).wrap(width));
        // A cell wider than the row keeps a row of its own.
        assert_eq!(wrapped(Style::Plain, "\u{17d8}a", 1), ["\u{17d8}", "a"]);
        // A word no row can hold is cut where the row fills.
        let url = wrapped(Style::Plain, "see https://example.com/a/b now", 10);
        assert_eq!(url, ["see", "https://ex", "ample.com/", "a/b now"]);
        // The line's own indentation hangs under every row it takes, as an
        // indented code row reads.
        let code = wrapped(Style::Secondary, "    one two three", 9);
        assert_eq!(code, ["    one", "    two", "    three"]);
        // A break never leaves the space it broke at at a row's end, and a
        // row never starts with it.
        let prose = wrapped(Style::Plain, "one two   three", 5);
        assert_eq!(prose, ["one", "two", "three"]);
        // Wide characters count their columns.
        assert_eq!(wrapped(Style::Plain, "中文字 ab", 7), ["中文字", "ab"]);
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
