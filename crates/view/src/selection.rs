//! What a drag over the screen selects, and the text it copies out of it.
//!
//! A selection anchors to the text, never to the screen: the run of the screen
//! it began in (a block of the history, the draft's border, a line of the
//! draft, a row above it), the name of one logical row in that run, and a byte
//! of the row's drawn text. Columns, screen rows and the copy itself are read
//! afresh from the last layout, so a rewrap, a streamed delta or a page that
//! scrolled under the pointer never moves what the person selected: the text
//! they took is the text they saw.
//!
//! The copy walks the logical rows the selection touches, once each, and asks
//! each row for its own source spelling. A soft wrap is joined back before it
//! is sliced, so the space it dropped comes back exactly once and a hanging
//! indent is never repeated; markers come back when the selection crosses
//! them; a table is emitted as the table it is, in `(row, col)` order.
//!
//! The history is a transcript, and its copy reads as one: a line's trailing
//! spaces go, and a blank line that separates nothing goes with them. Every
//! other run of the screen is the client's own text — the draft is what the
//! person typed, the border says what the session is — and copies exactly as
//! it is drawn. A run that names no row of its own (a rule, the fill of a
//! border, a frame) copies nothing: it is never a column of the copy.
use crate::{outline::Outline, page};
use lh_front::{
    Line,
    source::{self, Place, RowSource, Slot},
};
use std::{collections::BTreeMap, ops::Range, sync::Arc};

/// The most text one drag sends to a clipboard, in UTF-8 bytes. The same
/// bound a copied block has: one clipboard, one size.
pub(crate) const COPY_LIMIT: usize = 100_000;

/// Which half of a block a row belongs to. A selection anchors to this rather
/// than to the screen row a wrap made of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Half {
    /// The block's own rows: what a folded block still shows.
    Head,
    /// The rows an open block shows under its head.
    Body,
}

/// Which run of the screen a point anchors to.
///
/// The runs stand in the order they are drawn, and a point in one of them is
/// reached the same way whatever the others do: a drag that begins in the
/// history and ends in the draft copies both, in the order the two are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Band {
    /// A logical row of the history, in one block's half.
    History { key: page::Key, half: Half },
    /// A row of the text above the history: a fact, a notice, the pinned prompt.
    Above,
    /// The attachment strip above the draft's border.
    Strip,
    /// The draft's border.
    Border,
    /// A logical line of the draft's text.
    Draft,
}

impl Band {
    /// Whether a row of this band copies as it is drawn — blank lines and the
    /// spaces a line ends with kept — rather than as a transcript reads it.
    fn verbatim(self) -> bool {
        !matches!(self, Band::History { .. })
    }
}

/// One end of a selection: a logical row of one band, and a byte in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Point {
    pub band: Band,
    /// The row's name within its band, as the row's source names it.
    pub index: u32,
    /// A byte of the row's drawn text.
    pub at: u32,
}

/// One row of the screen, and what a point on it anchors to.
#[derive(Clone, Copy)]
pub(crate) struct Row<'a> {
    /// `None` where the row anchors nothing: a gap between two blocks, the
    /// banner above them, the blank rows under a short history.
    pub band: Option<Band>,
    /// What the row draws, where it draws anything at all.
    pub line: Option<&'a Line>,
    /// The screen row it stands on, where the screen shows it.
    pub at: Option<usize>,
}

/// The screen as a selection reads it: the rows above the history, the
/// history, and what lies below it.
pub(crate) struct Frame<'a> {
    /// Facts, faults and the prompt pinned above the history.
    pub above: &'a [Line],
    pub outline: &'a Outline<page::Key, Line>,
    /// The screen rows the history takes: its own, and the blank ones under them.
    pub history: usize,
    pub below: &'a Below,
}

/// Which rows a selection reads.
///
/// Two ends in the history are read out of the history whole, whatever the
/// screen shows of it: a row a scroll hid is still the row the person took,
/// and a click that takes a row takes all of it. A selection that reaches a
/// row above or below the history reads the screen instead, in the order the
/// screen reads: those rows are the screen's own, and no scroll reaches them.
#[derive(Clone, Copy)]
enum Scope {
    Layout,
    Screen,
}

/// The rows below the history: the attachment strip, the draft's border, and
/// the draft's own rows.
#[derive(Default)]
pub(crate) struct Below {
    pub strip: Option<Line>,
    pub border: Option<Line>,
    pub draft: Vec<Line>,
}

impl Below {
    /// The rows below the history, from what the composer painted: the draft's
    /// border comes first, and the draft's own rows under it. A screen one row
    /// tall keeps the draft and gives up the border.
    pub(crate) fn of(strip: Option<Line>, mut painted: Vec<Line>) -> Self {
        let mut border = None;
        if painted.len() > 1 {
            border = Some(painted.remove(0));
        }

        Self {
            strip,
            border,
            draft: painted,
        }
    }

    /// The rows below the history, top to bottom.
    pub(crate) fn rows(&self) -> impl Iterator<Item = Row<'_>> {
        let strip = self.strip.iter().map(|line| held(Band::Strip, line));
        let border = self.border.iter().map(|line| held(Band::Border, line));
        let draft = self.draft.iter().map(|line| held(Band::Draft, line));

        strip.chain(border).chain(draft)
    }

    /// The rows below the history, top to bottom.
    pub(crate) fn lines(&self) -> impl Iterator<Item = &Line> {
        self.strip
            .iter()
            .chain(self.border.iter())
            .chain(self.draft.iter())
    }

    /// The row `at` below the history, and the band it belongs to.
    pub(crate) fn get(&self, at: usize) -> Option<(Band, &Line)> {
        let mut at = at;
        if let Some(strip) = &self.strip {
            if at == 0 {
                return Some((Band::Strip, strip));
            }
            at -= 1;
        }
        if let Some(border) = &self.border {
            if at == 0 {
                return Some((Band::Border, border));
            }
            at -= 1;
        }

        self.draft.get(at).map(|line| (Band::Draft, line))
    }
}

/// One row of the screen that belongs to `band`, and draws `line`.
fn held(band: Band, line: &Line) -> Row<'_> {
    Row {
        band: Some(band),
        line: Some(line),
        at: None,
    }
}

impl Frame<'_> {
    /// The rows a selection of this scope reads, in the order it reads them,
    /// each with the screen row it stands on.
    fn rows(&self, scope: Scope) -> Vec<Row<'_>> {
        let mut rows = Vec::new();
        for (at, line) in self.above.iter().enumerate() {
            rows.push(Row {
                band: Some(Band::Above),
                line: Some(line),
                at: Some(at),
            });
        }

        match scope {
            Scope::Screen => {
                for (at, row) in self.outline.screen().iter().enumerate() {
                    let at = self.above.len() + at;

                    rows.push(Row {
                        band: band(row.key, row.part),
                        line: row.line(),
                        at: Some(at),
                    });
                }
                // A history shorter than its room leaves blank rows under it.
                for at in rows.len()..self.above.len() + self.history {
                    rows.push(Row {
                        band: None,
                        line: None,
                        at: Some(at),
                    });
                }
            }
            Scope::Layout => {
                let top = self.outline.top();
                for (index, row) in self.outline.rows().iter().enumerate() {
                    let at = index
                        .checked_sub(top)
                        .filter(|at| *at < self.history)
                        .map(|at| self.above.len() + at);

                    rows.push(Row {
                        band: band(row.key, row.part),
                        line: row.line(),
                        at,
                    });
                }
            }
        }

        let below = self.above.len() + self.history;
        for (at, row) in self.below.rows().enumerate() {
            rows.push(Row {
                at: Some(below + at),
                ..row
            });
        }

        rows
    }

    /// The screen rows the frame covers: the ones a drag may mark.
    fn height(&self) -> usize {
        self.above.len() + self.history + self.below.rows().count()
    }
}

/// The scope a selection of these two ends reads.
fn scope(anchor: Point, head: Point) -> Scope {
    match (anchor.band, head.band) {
        (Band::History { .. }, Band::History { .. }) => Scope::Layout,
        _ => Scope::Screen,
    }
}

/// The two ends of a selection, in reading order.
struct Ends {
    /// The screen row and display column the selection begins at.
    from: (usize, usize),
    /// Where it ends. `to.1` is a display column, snapped out to a cluster.
    to: (usize, usize),
}

/// The display-column ranges a selection marks, one per screen row, top to
/// bottom. A row outside the selection keeps none.
pub(crate) fn marks(frame: &Frame, anchor: Point, head: Point) -> Vec<Option<Range<usize>>> {
    let rows = frame.rows(scope(anchor, head));
    let mut marks = vec![None; frame.height()];
    let Some(ends) = ordered(&rows, anchor, head) else {
        return marks;
    };

    for (position, row) in rows.iter().enumerate() {
        if position < ends.from.0 || ends.to.0 < position {
            continue;
        }
        let (Some(line), Some(at)) = (row.line, row.at) else {
            continue;
        };
        let from = match position == ends.from.0 {
            true => ends.from.1,
            false => 0,
        };
        let to = match position == ends.to.0 {
            true => ends.to.1,
            false => usize::MAX,
        };
        marks[at] = paint(line, from, to);
    }

    marks
}

/// What a selection copies: the smart text, or how large it was.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Copied {
    Text(String),
    /// The text went past [`COPY_LIMIT`]: its true length in bytes.
    TooLarge(usize),
}

/// The text a selection copies, or `None` when it covers no text at all.
pub(crate) fn text(frame: &Frame, anchor: Point, head: Point) -> Option<Copied> {
    let rows = frame.rows(scope(anchor, head));
    let ends = ordered(&rows, anchor, head)?;

    let mut walk = Walk::default();
    for position in ends.from.0..=ends.to.0 {
        let Some(row) = rows.get(position) else {
            break;
        };
        let from = match position == ends.from.0 {
            true => ends.from.1,
            false => 0,
        };
        let to = match position == ends.to.0 {
            true => ends.to.1,
            false => usize::MAX,
        };

        let Some(line) = row.line else {
            // A gap row stands between two blocks: what a copy crossing it
            // keeps is one blank line.
            walk.separate();
            continue;
        };
        // A banner row belongs to no band: nothing of it carries a name, so
        // nothing of it is text of the copy.
        let Some(band) = row.band else {
            continue;
        };

        // A row that draws no text of its own — a blank line, a rule — is a
        // logical row like any other, and the only way in is by its name.
        match line.coverage() {
            Some((_, bytes)) if bytes.is_empty() => {
                let Some((row, _)) = line.source_at(0) else {
                    continue;
                };
                walk.silent(band, row);
            }
            _ => line.runs(from..to, |row, bytes| walk.reach(band, row, bytes)),
        }
    }

    walk.finish()
}

/// Names the rows above the history afresh, in reading order: one name per
/// logical row, so a copy of them anchors to the row it began on and no two
/// of them — two facts, each counted from zero of its own — share one.
pub(crate) fn name_above(lines: &mut [Line]) {
    let mut names: BTreeMap<usize, Arc<RowSource>> = BTreeMap::new();
    let mut next = 0;

    for line in lines {
        for span in &mut line.spans {
            let Some(slot) = &span.slot else {
                continue;
            };
            let identity = Arc::as_ptr(&slot.row) as usize;
            let at = slot.at;
            let old = slot.row.clone();
            let row = names.entry(identity).or_insert_with(|| {
                let mut source = (*old).clone();
                source.index = next;
                next += 1;

                Arc::new(source)
            });
            span.slot = Some(Slot {
                row: row.clone(),
                at,
            });
        }
    }
}

/// Where one end of a selection stands on the last layout: the screen row of
/// `rows` and the display column of its byte.
fn locate(rows: &[Row], point: Point) -> Option<(usize, usize)> {
    let mut last = None;
    for (position, row) in rows.iter().enumerate() {
        if row.band != Some(point.band) {
            continue;
        }
        let Some(line) = row.line else {
            continue;
        };
        let Some((row, from, to)) = named(line, point.index) else {
            continue;
        };
        if point.at < to {
            // A byte the row does not draw here (a dropped wrap gap) belongs
            // to the text that follows it, and a byte before this row's own
            // text belongs to its first column.
            let column = match point.at >= from {
                true => line
                    .columns_of(row, point.at..point.at + 1)
                    .map_or(0, |columns| columns.start),
                false => 0,
            };

            return Some((position, column));
        }
        last = Some((position, line.text()));
    }

    // Past the row's text: the last screen row of it, at its own end.
    let (position, text) = last?;
    Some((position, lh_front::width::columns(&text)))
}

/// Both ends in reading order: the earlier row first, and within one row the
/// smaller column.
fn ordered(rows: &[Row], anchor: Point, head: Point) -> Option<Ends> {
    let at = locate(rows, anchor)?;
    let other = locate(rows, head)?;

    Some(match (at.0, at.1) <= (other.0, other.1) {
        true => Ends {
            from: at,
            to: other,
        },
        false => Ends {
            from: other,
            to: at,
        },
    })
}

/// Which band a laid-out history row belongs to, and which half of its block.
fn band(key: Option<page::Key>, part: crate::outline::Part) -> Option<Band> {
    match (key, half(part)) {
        (Some(key), Some(half)) => Some(Band::History { key, half }),
        _ => None,
    }
}

/// The half of a block a laid-out row belongs to.
fn half(part: crate::outline::Part) -> Option<Half> {
    match part {
        crate::outline::Part::Head(_) => Some(Half::Head),
        crate::outline::Part::Body(_) => Some(Half::Body),
        crate::outline::Part::Gap => None,
    }
}

/// The row named `index` as this screen row draws it, and the bytes of its
/// drawn text the row shows.
fn named(line: &Line, index: u32) -> Option<(&Arc<RowSource>, u32, u32)> {
    let mut found: Option<(&Arc<RowSource>, u32, u32)> = None;
    for span in &line.spans {
        let Some(slot) = &span.slot else {
            continue;
        };
        if slot.row.index != index {
            continue;
        }
        let to = slot.at + span.text.len() as u32;
        found = Some(match found {
            None => (&slot.row, slot.at, to),
            Some((row, from, end)) => (row, from.min(slot.at), end.max(to)),
        });
    }

    found
}

/// The content columns of one screen row that the selection covers. Chrome
/// between two covered runs falls inside the mark; chrome past them does not.
fn paint(line: &Line, from: usize, to: usize) -> Option<Range<usize>> {
    let mut covered: Option<(usize, usize)> = None;
    line.runs(from..to, |row, bytes| {
        let Some(columns) = line.columns_of(row, bytes) else {
            return;
        };
        covered = Some(match covered {
            None => (columns.start, columns.end),
            Some((start, end)) => (start.min(columns.start), end.max(columns.end)),
        });
    });

    covered.map(|(start, end)| start..end)
}

/// One logical row the selection reached, once, and the bytes of it.
struct Run {
    /// The band the row was reached in: what tells a transcript from a draft.
    band: Band,
    row: Arc<RowSource>,
    from: u32,
    to: u32,
}

/// What the copy walks, in reading order.
enum Item {
    /// A logical row of text, by its place in the runs.
    Text(usize),
    /// A row that draws nothing — a rule, a quote's bare `>`, a list's marker
    /// with no words after it — copied as the spelling it stands for.
    Bare(Arc<RowSource>),
    /// A blank line the text has, and whether it is kept as it is drawn or
    /// dropped where it separates nothing.
    Blank { kept: bool },
}

/// The rows a selection reached, as one walk of the layout.
#[derive(Default)]
struct Walk {
    runs: Vec<Run>,
    items: Vec<Item>,
    /// Each row's place in `runs`, by identity: two screen rows of one soft
    /// wrap are one run, however the layout cut them.
    seen: BTreeMap<usize, usize>,
}

impl Walk {
    /// One run of one logical row, as some screen row of it drew it.
    fn reach(&mut self, band: Band, row: &Arc<RowSource>, bytes: Range<u32>) {
        let identity = Arc::as_ptr(row) as usize;
        match self.seen.get(&identity) {
            Some(&at) => {
                debug_assert!(
                    Arc::ptr_eq(&self.runs[at].row, row),
                    "one address is one row"
                );
                self.runs[at].from = self.runs[at].from.min(bytes.start);
                self.runs[at].to = self.runs[at].to.max(bytes.end);
            }
            None => {
                self.seen.insert(identity, self.runs.len());
                self.items.push(Item::Text(self.runs.len()));
                self.runs.push(Run {
                    band,
                    row: row.clone(),
                    from: bytes.start,
                    to: bytes.end,
                });
            }
        }
    }

    /// A logical row that draws nothing: a rule, a blank line, or a marker
    /// that stands alone.
    fn silent(&mut self, band: Band, row: &Arc<RowSource>) {
        // A cell that draws nothing is no text of the table's: the cells the
        // selection names are the ones it reached.
        if let Place::Cell { .. } = row.place {
            return;
        }

        // A row that stands for a spelling of its own — a rule's `---`, a
        // quote's `>`, a list's marker — is a line of the text, kept even
        // where a blank one would be dropped.
        if row.prefix.is_some() {
            self.items.push(Item::Bare(row.clone()));

            return;
        }

        // A row of text with nothing in it is a blank line: a fence's own, or
        // one between two paragraphs of a block.
        self.items.push(Item::Blank {
            kept: band.verbatim(),
        });
    }

    /// A gap row: two blocks met, and a copy keeps one blank line between them.
    fn separate(&mut self) {
        if !self.items.is_empty() {
            self.items.push(Item::Blank { kept: false });
        }
    }

    /// The copy, in reading order, or how large it would have been.
    fn finish(self) -> Option<Copied> {
        let mut out = Writer::default();
        let mut at = 0;
        while at < self.items.len() {
            match &self.items[at] {
                Item::Text(run) => {
                    if !matches!(self.runs[*run].row.place, Place::Cell { .. }) {
                        let run = &self.runs[*run];
                        match run.band.verbatim() {
                            true => out.kept(&row_text(run)),
                            false => out.line(&row_text(run)),
                        }
                        at += 1;
                        continue;
                    }
                    let mut cells = Vec::new();
                    while let Some(Item::Text(run)) = self.items.get(at) {
                        if !matches!(self.runs[*run].row.place, Place::Cell { .. }) {
                            break;
                        }
                        cells.push(*run);
                        at += 1;
                    }
                    tables(&mut out, &self.runs, &cells);
                    continue;
                }
                Item::Bare(row) => out.line(row.prefix.as_deref().unwrap_or_default()),
                Item::Blank { kept: true } => out.kept(""),
                Item::Blank { kept: false } => out.line(""),
            }
            at += 1;
        }

        out.finish()
    }
}

/// One logical row's source spelling: its structural prefix, then the text
/// the selection covers, with the markers its edges cross.
///
/// A row the selection covers whole is copied by the same rule as a word
/// picked out of one: every node whose edge the selection passes is written
/// as its source wrote it, so `x **bold**` comes back with its markers, while
/// a row that is one span — `` `foo.rs` `` and nothing else — copies
/// `foo.rs`, because its edges were not crossed, only reached.
fn row_text(run: &Run) -> String {
    let mut text = String::new();
    if run.from == 0
        && let Some(prefix) = &run.row.prefix
    {
        text.push_str(prefix);
    }
    text.push_str(&source::copy_row(&run.row, run.from, run.to));

    text
}

/// The touched cells of a table, split into the tables they belong to and
/// emitted in `(row, col)` order.
fn tables(out: &mut Writer, runs: &[Run], cells: &[usize]) {
    let mut table: Vec<usize> = Vec::new();
    let mut previous: Option<(u32, u32)> = None;
    for at in cells {
        let Place::Cell { row, col, .. } = runs[*at].row.place else {
            continue;
        };
        // A table's cells come in reading order, so a cell that does not
        // follow the one before it begins another table.
        let fresh = previous.is_none_or(|previous| (row, col) <= previous);
        if fresh && !table.is_empty() {
            table_out(out, runs, &table);
            table.clear();
        }
        table.push(*at);
        previous = Some((row, col));
    }
    if !table.is_empty() {
        table_out(out, runs, &table);
    }
}

/// One cell of a table the selection touched, by its place in that table.
#[derive(Clone, Copy)]
struct Placed {
    row: u32,
    col: u32,
    /// The run that holds the cell's text.
    run: usize,
}

impl Placed {
    /// The cell the run at `run` stands for, unless it is not a cell at all.
    fn of(runs: &[Run], run: usize) -> Option<Self> {
        let Place::Cell { row, col, .. } = runs[run].row.place else {
            return None;
        };

        Some(Self { row, col, run })
    }

    /// How many columns the table it belongs to has.
    fn width(self, runs: &[Run]) -> u32 {
        match runs[self.run].row.place {
            Place::Cell { columns, .. } => columns,
            _ => 0,
        }
    }
}

/// One table's touched cells: a single cell copies as itself, one row of them
/// as a row, and more as the table they came from.
fn table_out(out: &mut Writer, runs: &[Run], cells: &[usize]) {
    let mut placed: Vec<Placed> = cells
        .iter()
        .filter_map(|run| Placed::of(runs, *run))
        .collect();
    placed.sort_by_key(|cell| (cell.row, cell.col));

    let Some(&first) = placed.first() else {
        return;
    };
    let columns = placed
        .iter()
        .map(|cell| cell.width(runs))
        .max()
        .unwrap_or(0);
    let rows = placed.iter().filter(|cell| cell.row == first.row).count();

    if let [cell] = placed[..] {
        out.line(&row_text(&runs[cell.run]));

        return;
    }
    if rows == placed.len() {
        // One row of a table: the cells the drag touched, in column order.
        let mut text = String::from("|");
        for cell in &placed {
            text.push(' ');
            text.push_str(&cell_text(&runs[cell.run]));
            text.push_str(" |");
        }
        out.line(&text);

        return;
    }

    // More than one row: a table a reader can paste back, every row as wide
    // as the table is, the cells the drag missed left empty.
    let mut start = 0;
    while start < placed.len() {
        let row = placed[start].row;
        let end = start
            + placed[start..]
                .iter()
                .take_while(|cell| cell.row == row)
                .count();
        let mut text = String::from("|");
        for col in 0..columns {
            text.push(' ');
            if let Some(cell) = placed[start..end].iter().find(|cell| cell.col == col) {
                text.push_str(&cell_text(&runs[cell.run]));
            }
            text.push_str(" |");
        }
        out.line(&text);
        if start == 0 {
            out.line(&separator(columns));
        }
        start = end;
    }
}

/// One cell's text as a table row holds it: a bare pipe would end the cell.
fn cell_text(run: &Run) -> String {
    let text = row_text(run);
    let mut out = String::with_capacity(text.len());
    let mut slashes = 0;
    for ch in text.chars() {
        if ch == '|' && slashes % 2 == 0 {
            out.push('\\');
        }
        slashes = match ch {
            '\\' => slashes + 1,
            _ => 0,
        };
        out.push(ch);
    }

    out
}

/// The delimiter row under a table's first row.
fn separator(columns: u32) -> String {
    let mut text = String::from("|");

    for _ in 0..columns {
        text.push_str(" --- |");
    }

    text
}

/// The copy as it is built: its lines, the bytes kept, and the bytes it would
/// have been, which keeps counting past the limit so the person is told how
/// large the text they selected is.
#[derive(Default)]
struct Writer {
    /// Each line kept, and whether it is kept as it was drawn.
    lines: Vec<(String, bool)>,
    kept: usize,
    total: usize,
}

impl Writer {
    /// One line of the copy, its trailing spaces left off. A blank line that
    /// separates nothing — a leading one, or a second in a row — is dropped.
    fn line(&mut self, text: &str) {
        self.push(text.trim_end(), false);
    }

    /// One line of the copy as it was drawn: a draft's own text keeps the
    /// spaces its lines end with and the blank lines it has, because the
    /// person wrote them.
    fn kept(&mut self, text: &str) {
        self.push(text, true);
    }

    fn push(&mut self, text: &str, kept: bool) {
        self.total = self.total.saturating_add(text.len() + 1);
        let blank = text.is_empty()
            && (self.lines.is_empty()
                || self.lines.last().is_some_and(|(line, _)| line.is_empty()));
        if !kept && blank {
            return;
        }
        if self.kept.saturating_add(text.len() + 1) > COPY_LIMIT {
            return;
        }

        self.kept += text.len() + 1;
        self.lines.push((text.to_owned(), kept));
    }

    fn finish(mut self) -> Option<Copied> {
        while self
            .lines
            .last()
            .is_some_and(|(text, kept)| text.is_empty() && !kept)
        {
            self.lines.pop();
        }
        if self.total > COPY_LIMIT {
            return Some(Copied::TooLarge(self.total - 1));
        }
        if self.lines.is_empty() {
            return None;
        }

        let lines: Vec<String> = self.lines.into_iter().map(|(text, _)| text).collect();

        Some(Copied::Text(lines.join("\n")))
    }
}

#[cfg(test)]
#[path = "selection/tests.rs"]
mod tests;
