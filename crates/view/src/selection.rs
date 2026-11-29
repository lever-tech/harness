//! What a drag over the history selects, and the text it copies out of it.
//!
//! A selection anchors to the text, never to the screen: a block, the half of
//! it (head or body), the name of one logical row in that half, and a byte of
//! the row's drawn text. Columns, screen rows and the copy itself are read
//! afresh from the last layout, so a rewrap, a streamed delta or a page that
//! scrolled under the pointer never moves what the person selected: the text
//! they took is the text they saw.
//!
//! The copy walks the logical rows the selection touches, once each, and asks
//! each row for its own source spelling. A soft wrap is joined back before it
//! is sliced, so the space it dropped comes back exactly once and a hanging
//! indent is never repeated; markers come back when the selection crosses
//! them; a table is emitted as the table it is, in `(row, col)` order.
use crate::{outline::Outline, page};
use lh_front::{
    Line,
    source::{self, Place, RowSource},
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

/// One end of a selection: a logical row of one block part, and a byte in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Point {
    pub key: page::Key,
    pub half: Half,
    /// The row's name within `(key, half)`.
    pub index: u32,
    /// A byte of the row's drawn text.
    pub at: u32,
}

/// The two ends of a selection, in reading order.
struct Ends {
    /// The screen row and display column the selection begins at.
    from: (usize, usize),
    /// Where it ends. `to.1` is a display column, snapped out to a cluster.
    to: (usize, usize),
}

/// The display-column ranges a selection marks, one per screen row, top to
/// bottom of the history. A row outside the selection keeps none.
pub(crate) fn marks(
    outline: &Outline<page::Key, Line>,
    anchor: Point,
    head: Point,
    height: usize,
) -> Vec<Option<Range<usize>>> {
    let mut marks = vec![None; height];
    let Some(ends) = ordered(outline, anchor, head) else {
        return marks;
    };

    let top = outline.top();
    for (at, mark) in marks.iter_mut().enumerate() {
        let position = top + at;
        if position < ends.from.0 || ends.to.0 < position {
            continue;
        }
        let Some(line) = outline.rows().get(position).and_then(|row| row.line()) else {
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
        *mark = paint(line, from, to);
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
pub(crate) fn text(
    outline: &Outline<page::Key, Line>,
    anchor: Point,
    head: Point,
) -> Option<Copied> {
    let ends = ordered(outline, anchor, head)?;

    let mut walk = Walk::default();
    for position in ends.from.0..=ends.to.0 {
        let Some(row) = outline.rows().get(position) else {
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

        let Some(line) = row.line() else {
            // A gap row stands between two blocks: what a copy crossing it
            // keeps is one blank line.
            walk.separate();
            continue;
        };

        // A row that draws no text of its own — a blank line, a rule — is a
        // logical row like any other, and the only way in is by its name.
        match line.coverage() {
            Some((_, bytes)) if bytes.is_empty() => {
                let Some((row, _)) = line.source_at(0) else {
                    continue;
                };
                walk.silent(row);
            }
            _ => line.runs(from..to, |row, bytes| walk.reach(row, bytes)),
        }
    }

    walk.finish()
}

/// Where one end of a selection stands on the last layout: the screen row in
/// `Outline::rows` and the display column of its byte.
fn locate(outline: &Outline<page::Key, Line>, point: Point) -> Option<(usize, usize)> {
    let mut last = None;
    for (position, row) in outline.rows().iter().enumerate() {
        if row.key != Some(point.key) || half(row.part) != Some(point.half) {
            continue;
        }
        let Some(line) = row.line() else {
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
fn ordered(outline: &Outline<page::Key, Line>, anchor: Point, head: Point) -> Option<Ends> {
    let at = locate(outline, anchor)?;
    let other = locate(outline, head)?;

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
    /// A blank line inside a block, or the gap between two blocks.
    Blank,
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
    fn reach(&mut self, row: &Arc<RowSource>, bytes: Range<u32>) {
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
                    row: row.clone(),
                    from: bytes.start,
                    to: bytes.end,
                });
            }
        }
    }

    /// A logical row that draws nothing: a rule, a blank line, or a marker
    /// that stands alone.
    fn silent(&mut self, row: &Arc<RowSource>) {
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
        self.items.push(Item::Blank);
    }

    /// A gap row: two blocks met, and a copy keeps one blank line between them.
    fn separate(&mut self) {
        if !self.items.is_empty() {
            self.items.push(Item::Blank);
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
                        out.line(&row_text(&self.runs[*run]));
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
                Item::Blank => out.line(""),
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
    lines: Vec<String>,
    kept: usize,
    total: usize,
}

impl Writer {
    /// One line of the copy, its trailing spaces left off. A blank line that
    /// separates nothing — a leading one, or a second in a row — is dropped.
    fn line(&mut self, text: &str) {
        let text = text.trim_end();
        self.total = self.total.saturating_add(text.len() + 1);
        if text.is_empty()
            && (self.lines.is_empty() || self.lines.last().is_some_and(String::is_empty))
        {
            return;
        }
        if self.kept.saturating_add(text.len() + 1) > COPY_LIMIT {
            return;
        }

        self.kept += text.len() + 1;
        self.lines.push(text.to_owned());
    }

    fn finish(mut self) -> Option<Copied> {
        while self.lines.last().is_some_and(String::is_empty) {
            self.lines.pop();
        }
        if self.total > COPY_LIMIT {
            return Some(Copied::TooLarge(self.total - 1));
        }
        if self.lines.is_empty() {
            return None;
        }

        Some(Copied::Text(self.lines.join("\n")))
    }
}

#[cfg(test)]
#[path = "selection/tests.rs"]
mod tests;
