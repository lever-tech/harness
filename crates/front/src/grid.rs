//! Width-dependent terminal projection of the one logical document. Cache
//! retains layout metadata and viewport lines; Frame carries only styled
//! spans, fill and cursor. Rules expand, tables box, queued prompts clip.
use crate::line::{Line, Row, RowKind, Style};
use crate::width::columns;
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    hash::{Hash, Hasher},
    rc::Rc,
    sync::Arc,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Size {
    pub width: u16,
    pub height: u16,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub row: u16,
    pub column: u16,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fill {
    #[default]
    None,
    User,
    Badge,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span<'a> {
    pub style: Style,
    pub text: Cow<'a, str>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameRow<'a> {
    pub fill: Fill,
    pub spans: Vec<Span<'a>>,
}
/// Terminal projection only. No browser ABI, schema, hits, blocks or serde.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub size: Size,
    pub rows: Vec<FrameRow<'a>>,
    pub cursor: Option<Cursor>,
}
impl Frame<'static> {
    /// Consume already wrapped semantic rows: no copied scene or second Style
    /// vocabulary. Pointer geometry remains in Local, not the display frame.
    pub fn from_lines(size: Size, rows: Vec<Line>, cursor: Option<(usize, usize)>) -> Self {
        Self {
            size,
            rows: rows
                .into_iter()
                .map(|line| FrameRow {
                    fill: if line.0.iter().any(|(style, _)| *style == Style::User) {
                        Fill::User
                    } else {
                        Fill::None
                    },
                    spans: line
                        .0
                        .into_iter()
                        .map(|(style, text)| Span {
                            style,
                            text: Cow::Owned(text),
                        })
                        .collect(),
                })
                .collect(),
            cursor: cursor.map(|(row, column)| Cursor {
                row: row as u16,
                column: column as u16,
            }),
        }
    }
}

/// Incremental layout metadata keyed by immutable document row identities.
/// Keeps only the requested visible projection, never another wrapped window.
#[derive(Default)]
pub struct Cache {
    width: usize,
    groups: Vec<Cached>,
    starts: Vec<usize>,
    total: usize,
    #[cfg(test)]
    wrapped: usize,
}
struct Cached {
    ids: Vec<u64>,
    signature: u64,
    columns: Option<Vec<(usize, usize)>>,
    measured: bool,
    source: std::ops::Range<usize>,
    offsets: Vec<usize>,
    height: usize,
    table: Option<Arc<TableGeometry>>,
    top: bool,
    bottom: bool,
    screen: std::ops::Range<usize>,
    visible: Option<(std::ops::Range<usize>, Vec<Line>)>,
}
impl Cache {
    /// Keep row-level layout metadata, not wrapped table text. Table geometry
    /// is shared across its rows; only a changed row or geometry reflows it.
    pub fn sync(&mut self, body: &[Row], width: usize) {
        let width = width.max(1);
        let mut previous: std::collections::BTreeMap<_, _> = if width == self.width {
            std::mem::take(&mut self.groups)
                .into_iter()
                .filter_map(|group| group.ids.first().copied().map(|id| (id, group)))
                .collect()
        } else {
            self.groups.clear();
            std::collections::BTreeMap::new()
        };
        self.width = width;
        self.starts.clear();
        self.total = 0;
        let mut from = 0;
        while from < body.len() {
            let mut end = from + 1;
            while end < body.len() && continues(&body[end - 1], &body[end]) {
                end += 1;
            }
            let rows = &body[from..end];
            let ids: Vec<_> = rows.iter().map(|row| row.id).collect();
            let signature = layout_signature(rows);
            let held = previous
                .remove(&ids[0])
                .filter(|group| group.ids == ids && group.signature == signature);
            let mut group = held.unwrap_or_else(|| Cached {
                ids,
                signature,
                // Join only a changed logical row in temporary scratch. Its
                // natural column widths survive as numbers, never cell text.
                columns: if matches!(rows[0].kind, RowKind::Table { .. }) {
                    table_columns(&join(rows))
                } else {
                    None
                },
                measured: false,
                source: from..end,
                offsets: Vec::new(),
                height: 0,
                table: None,
                top: false,
                bottom: false,
                screen: 0..0,
                visible: None,
            });
            group.source = from..end;
            self.groups.push(group);
            from = end;
        }
        let mut at = 0;
        while at < self.groups.len() {
            let mut end = at + 1;
            let table = if let Some(columns) = &self.groups[at].columns {
                while end < self.groups.len()
                    && self.groups[end].columns.as_ref().is_some_and(|next| {
                        columns
                            .iter()
                            .map(|(id, _)| id)
                            .eq(next.iter().map(|(id, _)| id))
                    })
                {
                    end += 1;
                }
                Some(Arc::new(column_geometry(
                    self.groups[at..end]
                        .iter()
                        .filter_map(|group| group.columns.as_deref()),
                    width,
                )))
            } else {
                None
            };
            for (index, group) in self.groups[at..end].iter_mut().enumerate() {
                if !group.measured || group.table.as_deref() != table.as_deref() {
                    let (_, offsets, height) =
                        cached_layout(&body[group.source.clone()], width, table.as_deref(), 0..0);
                    #[cfg(test)]
                    {
                        self.wrapped += group.source.len();
                    }
                    group.offsets = offsets;
                    group.height = height;
                    group.measured = true;
                    group.visible = None;
                }
                // Replace even an equal old Arc: one geometry per current run,
                // not a surviving copy from every historical append.
                group.table = table.clone();
                group.top = index == 0;
                group.bottom = at + index + 1 == end;
                let boxed = matches!(table.as_deref(), Some(TableGeometry::Boxed { .. }));
                let leading = usize::from(boxed && group.top);
                group.screen = self.total..self.total + leading + group.height + usize::from(boxed);
                self.starts
                    .extend(group.offsets.iter().enumerate().map(|(piece, offset)| {
                        self.total + offset + if piece == 0 { 0 } else { leading }
                    }));
                self.total = group.screen.end;
            }
            at = end;
        }
    }
    pub fn starts(&self) -> &[usize] {
        &self.starts
    }
    pub fn total(&self) -> usize {
        self.total
    }
    /// Only the requested content lines survive. Borders are cheap projection
    /// metadata: changing a row's first/last position never rewraps its cells.
    pub fn visible(&mut self, body: &[Row], requested: std::ops::Range<usize>) -> Vec<Line> {
        let mut out = Vec::new();
        for group in &mut self.groups {
            let from = requested.start.max(group.screen.start);
            let end = requested.end.min(group.screen.end);
            if from >= end {
                group.visible = None;
                continue;
            }
            let widths = match group.table.as_deref() {
                Some(TableGeometry::Boxed { widths, .. }) => Some(widths),
                _ => None,
            };
            let leading = usize::from(widths.is_some() && group.top);
            let start = group.screen.start + leading;
            let stop = start + group.height;
            if let Some(widths) = widths
                && group.top
                && from == group.screen.start
            {
                out.push(edge(widths, TOP));
            }
            let wanted = from.max(start).saturating_sub(start)..end.min(stop).saturating_sub(start);
            if wanted.start < wanted.end {
                let held = group
                    .visible
                    .take()
                    .filter(|(held, _)| held.start <= wanted.start && held.end >= wanted.end);
                let visible = match held {
                    Some((held, mut lines)) => {
                        lines.truncate(wanted.end - held.start);
                        lines.drain(..wanted.start - held.start);
                        lines
                    }
                    None => {
                        let (lines, _, _) = cached_layout(
                            &body[group.source.clone()],
                            self.width,
                            group.table.as_deref(),
                            wanted.clone(),
                        );
                        #[cfg(test)]
                        {
                            self.wrapped += group.source.len();
                        }
                        lines
                    }
                };
                out.extend_from_slice(&visible);
                group.visible = Some((wanted, visible));
            } else {
                group.visible = None;
            }
            if let Some(widths) = widths
                && from <= stop
                && stop < end
            {
                out.push(edge(widths, if group.bottom { BOTTOM } else { MIDDLE }));
            }
        }
        out
    }
}

/// Row ids name source hits, not content revisions. Hash only layout inputs,
/// including piece seams and styles, without retaining another source copy.
fn layout_signature(rows: &[Row]) -> u64 {
    fn line(line: &Line, hash: &mut impl Hasher) {
        line.0.len().hash(hash);
        for (style, text) in &line.0 {
            (*style as u8).hash(hash);
            text.hash(hash);
        }
    }
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    rows.len().hash(&mut hash);
    for row in rows {
        (row.part.start, row.part.end, row.part.total).hash(&mut hash);
        std::mem::discriminant(&row.kind).hash(&mut hash);
        line(&row.line, &mut hash);
        match &row.kind {
            RowKind::List { depth, marker, .. } => {
                depth.hash(&mut hash);
                marker.hash(&mut hash);
            }
            RowKind::Table { header, cells } => {
                header.hash(&mut hash);
                cells.len().hash(&mut hash);
                for cell in cells {
                    (cell.column, cell.offset, cell.total).hash(&mut hash);
                    line(&cell.line, &mut hash);
                }
            }
            _ => {}
        }
    }
    hash.finish()
}

fn cached_layout(
    rows: &[Row],
    width: usize,
    table: Option<&TableGeometry>,
    requested: std::ops::Range<usize>,
) -> (Vec<Line>, Vec<usize>, usize) {
    let Some(table) = table else {
        let logical = join(rows);
        if matches!(logical.kind, RowKind::Rule | RowKind::Queued { .. }) {
            let lines = if requested.contains(&0) {
                row(&logical, width)
            } else {
                Vec::new()
            };
            return (lines, vec![0; rows.len()], 1);
        }
        let line = row_line(&logical);
        let prefix = line.0.iter().map(|(_, text)| text.len()).sum::<usize>()
            - logical
                .line
                .0
                .iter()
                .map(|(_, text)| text.len())
                .sum::<usize>();
        let mut offsets = Vec::with_capacity(rows.len());
        let mut last = 0;
        let (lines, height) = line.wrap_range(width, requested, |index, byte| {
            // Piece seams are ordered. Resolve each against the last screen
            // start <= its byte, exactly like the full layout's partition.
            while offsets.len() < rows.len()
                && (rows[offsets.len()].part.start - logical.part.start) as usize + prefix < byte
            {
                offsets.push(last);
            }
            last = index;
        });
        offsets.resize(rows.len(), last);
        return (lines, offsets, height);
    };
    let logical = join(rows);
    let (lines, cells, height) = table_row_layout(&logical, width, table, requested);
    let offsets = rows
        .iter()
        .map(|row| table_piece_offset(row, &logical, &cells).unwrap_or(0))
        .collect();
    (lines, offsets, height)
}

/// A source gap and the synthetic hanging cells omitted at a soft wrap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyBreak {
    pub gap: String,
    pub indent: usize,
}

/// Copy geometry is sparse in source pieces and selected screen rows, never
/// in the full wrapped height of a retained logical row.
struct CopyLayout {
    source: std::ops::Range<usize>,
    text: String,
    offsets: Vec<usize>,
    lines: Vec<(usize, std::ops::Range<usize>)>,
    indent: usize,
    #[cfg(test)]
    materialized: usize,
}
impl CopyLayout {
    fn new(
        body: &[Row],
        width: usize,
        rows: &[Option<(u64, usize)>],
        source: std::ops::Range<usize>,
    ) -> Self {
        let held = join(&body[source.clone()]);
        let line = row_line(&held);
        let text = line.text();
        let prefix = text.len()
            - held
                .line
                .0
                .iter()
                .map(|(_, text)| text.len())
                .sum::<usize>();
        // A wrapped row's hang: cells on screen, bytes in its text.
        let (indent, hang) =
            match crate::line::stem(&text).filter(|stem| columns(stem) < width.max(1)) {
                Some(stem) => (columns(stem), stem.len()),
                None => {
                    let indent = text.bytes().take_while(|byte| *byte == b' ').count();
                    let indent = if indent < width.max(1) { indent } else { 0 };
                    (indent, indent)
                }
            };
        let mut offsets = Vec::with_capacity(source.len());
        let mut last = 0;
        let (_, height) = line.wrap_range(width, 0..0, |index, byte| {
            while offsets.len() < source.len()
                && body[source.start + offsets.len()]
                    .part
                    .start
                    .saturating_sub(held.part.start) as usize
                    + prefix
                    < byte
            {
                offsets.push(last);
            }
            last = index;
        });
        offsets.resize(source.len(), last);
        let mut selected: Vec<_> = rows
            .iter()
            .filter_map(|row| {
                let (id, offset) = (*row)?;
                let at = body[source.clone()].iter().position(|row| row.id == id)?;
                offsets[at]
                    .checked_add(offset)
                    .filter(|screen| *screen < height)
            })
            .collect();
        selected.sort_unstable();
        selected.dedup();
        let mut lines = Vec::with_capacity(selected.len());
        #[cfg(test)]
        let mut materialized = 0;
        let mut at = 0;
        while at < selected.len() {
            let mut end = at + 1;
            while end < selected.len() && selected[end] == selected[end - 1] + 1 {
                end += 1;
            }
            // Actual viewport selections form one run within a source group.
            // Keep disjoint input sparse too, rather than owning the gap.
            let requested = selected[at]..selected[end - 1] + 1;
            let mut starts = Vec::with_capacity(end - at);
            let (wrapped, _) = line.wrap_range(width, requested.clone(), |index, byte| {
                if requested.contains(&index) {
                    starts.push(byte);
                }
            });
            #[cfg(test)]
            {
                materialized += wrapped.len();
            }
            for (index, (start, line)) in starts.into_iter().zip(wrapped).enumerate() {
                let screen = requested.start + index;
                let end = start + line.0.iter().map(|(_, text)| text.len()).sum::<usize>()
                    - if screen == 0 { 0 } else { hang };
                lines.push((screen, start..end));
            }
            at = end;
        }
        Self {
            source,
            text,
            offsets,
            lines,
            indent,
            #[cfg(test)]
            materialized,
        }
    }
    fn screen(&self, at: usize, offset: usize) -> Option<usize> {
        self.offsets
            .get(at.checked_sub(self.source.start)?)?
            .checked_add(offset)
    }
    fn line(&self, screen: usize) -> Option<&std::ops::Range<usize>> {
        let at = self
            .lines
            .binary_search_by_key(&screen, |(screen, _)| *screen)
            .ok()?;
        Some(&self.lines[at].1)
    }
}

/// Separators between selected screen rows. A soft wrap restores the source
/// gap (or no gap within a long word); tables and hard rows keep their newline.
/// This is computed only for an explicit copy, never during frame painting.
pub fn copy_breaks(
    body: &[Row],
    width: usize,
    rows: &[Option<(u64, usize)>],
) -> Vec<Option<CopyBreak>> {
    let mut layout: Option<CopyLayout> = None;
    let mut breaks = vec![None; rows.len()];
    for index in 1..rows.len() {
        let (Some((previous, previous_wrap)), Some((current, current_wrap))) =
            (rows[index - 1], rows[index])
        else {
            continue;
        };
        let Some(before) = body.iter().position(|row| row.id == previous) else {
            continue;
        };
        let Some(at) = body.iter().position(|row| row.id == current) else {
            continue;
        };
        if matches!(
            body[at].kind,
            RowKind::Table { .. } | RowKind::Rule | RowKind::Queued { .. }
        ) {
            continue;
        }
        let mut from = at;
        while from > 0 && continues(&body[from - 1], &body[from]) {
            from -= 1;
        }
        let mut end = at + 1;
        while end < body.len() && continues(&body[end - 1], &body[end]) {
            end += 1;
        }
        if before < from || before >= end {
            continue;
        }
        if layout
            .as_ref()
            .is_none_or(|held| held.source != (from..end))
        {
            layout = Some(CopyLayout::new(body, width, rows, from..end));
        }
        let held = layout.as_ref().expect("installed copy layout");
        let (Some(previous), Some(current)) = (
            held.screen(before, previous_wrap),
            held.screen(at, current_wrap),
        ) else {
            continue;
        };
        if previous.checked_add(1) != Some(current) {
            continue;
        }
        if let (Some(previous), Some(current)) = (held.line(previous), held.line(current))
            && let Some(gap) = held.text.get(previous.end..current.start)
            && gap.bytes().all(|byte| byte == b' ')
        {
            breaks[index] = Some(CopyBreak {
                gap: gap.into(),
                indent: held.indent,
            });
        }
    }
    breaks
}

/// A table's box: the pipe down its sides and between its cells, the dash of
/// its rules, and the left, crossing and right characters of each rule.
pub const PIPE: char = '\u{2502}';
pub const DASH: char = '\u{2500}';
/// `┌ ┬ ┐`, the rule above the first row.
const TOP: (char, char, char) = ('\u{250c}', '\u{252c}', '\u{2510}');
/// `├ ┼ ┤`, a rule between two rows.
const MIDDLE: (char, char, char) = ('\u{251c}', '\u{253c}', '\u{2524}');
/// `└ ┴ ┘`, the rule under the last row.
const BOTTOM: (char, char, char) = ('\u{2514}', '\u{2534}', '\u{2518}');
/// The narrowest a table's column is squeezed to before its rows show as they
/// were written; a cell wider than its column wraps, so nothing is lost and
/// the box keeps its borders however narrow the screen is.
const CELL: usize = 1;

/// Rows at `width` columns: a rule takes the width, a run of table rows one
/// box, and every other row as many screen rows as its text needs.
pub fn rows(body: &[Row], width: usize) -> Vec<Line> {
    layout(body, width).0
}

/// Storage pieces are NOT new Markdown rows. Rejoin only the resident pieces
/// in bounded projection scratch before wrapping; no synthetic spaces/borders.
pub(crate) fn layout(body: &[Row], width: usize) -> (Vec<Line>, Vec<usize>) {
    let mut logical = Vec::new();
    let mut owners = Vec::with_capacity(body.len());
    let mut at = 0;
    while at < body.len() {
        let mut end = at + 1;
        while end < body.len() && continues(&body[end - 1], &body[end]) {
            end += 1;
        }
        let index = logical.len();
        logical.push(join(&body[at..end]));
        owners.extend(std::iter::repeat_n(index, end - at));
        at = end;
    }
    let mut out = Vec::new();
    let mut starts = Vec::with_capacity(logical.len());
    let mut byte_starts = vec![None; logical.len()];
    let mut cell_starts: Vec<Vec<CellScreen>> = (0..logical.len()).map(|_| Vec::new()).collect();
    at = 0;
    while at < logical.len() {
        if matches!(logical[at].kind, RowKind::Table { .. }) {
            let mut end = at + 1;
            while end < logical.len() && same_columns(&logical[at], &logical[end]) {
                end += 1;
            }
            let base = out.len();
            let table = table_full_layout(&logical[at..end], width.max(1));
            out.extend(table.lines);
            starts.extend(table.starts.into_iter().map(|offset| base + offset));
            for (slot, cells) in cell_starts[at..end].iter_mut().zip(table.cells) {
                *slot = cells
                    .into_iter()
                    .map(|mut cell| {
                        cell.screen += base;
                        cell
                    })
                    .collect();
            }
            at = end;
        } else {
            starts.push(out.len());
            let held = &logical[at];
            if matches!(held.kind, RowKind::Rule | RowKind::Queued { .. }) {
                out.extend(row(held, width));
            } else {
                let line = row_line(held);
                let prefix = line.0.iter().map(|(_, text)| text.len()).sum::<usize>()
                    - held
                        .line
                        .0
                        .iter()
                        .map(|(_, text)| text.len())
                        .sum::<usize>();
                let (lines, offsets) = line.wrap_map(width);
                out.extend(lines);
                byte_starts[at] = Some((offsets, prefix));
            }
            at += 1;
        }
    }
    let offsets = owners
        .into_iter()
        .enumerate()
        .map(|(index, owner)| {
            if let Some(offset) =
                table_piece_offset(&body[index], &logical[owner], &cell_starts[owner])
            {
                return offset;
            }
            let inner = byte_starts[owner].as_ref().map_or(0, |(offsets, prefix)| {
                let byte = (body[index].part.start - logical[owner].part.start) as usize + prefix;
                offsets
                    .partition_point(|start| *start <= byte)
                    .saturating_sub(1)
            });
            starts[owner] + inner
        })
        .collect();
    (out, offsets)
}

fn table_piece_offset(piece: &Row, logical: &Row, cells: &[CellScreen]) -> Option<usize> {
    if piece.part.start != logical.part.start
        && let RowKind::Table { cells: parts, .. } = &piece.kind
        && let Some(part) = parts.first()
        && let Some(cell) = cells.iter().find(|cell| cell.column == part.column)
    {
        let byte = part.offset.saturating_sub(cell.offset) + cell.prefix;
        Some(
            cell.screen
                + cell
                    .bytes
                    .partition_point(|start| *start <= byte)
                    .saturating_sub(1),
        )
    } else {
        None
    }
}

fn same_columns(a: &Row, b: &Row) -> bool {
    match (&a.kind, &b.kind) {
        (RowKind::Table { cells: a, .. }, RowKind::Table { cells: b, .. }) => a
            .iter()
            .map(|cell| cell.column)
            .eq(b.iter().map(|cell| cell.column)),
        _ => false,
    }
}

pub(crate) fn continues(previous: &Row, next: &Row) -> bool {
    previous.part.end > 0
        && previous.part.end < previous.part.total
        && previous.part.end == next.part.start
        && previous.part.total == next.part.total
        && match (previous.origin, next.origin) {
            (Some(a), Some(b)) => (a.index, a.row, a.source) == (b.index, b.row, b.source),
            (None, None) => previous.kind.name() == next.kind.name(),
            _ => false,
        }
}

fn join(rows: &[Row]) -> Row {
    let mut held = rows[0].clone();
    if held.part.total == 0
        && let RowKind::Table { cells, .. } = &mut held.kind
    {
        for (column, cell) in cells.iter_mut().enumerate() {
            cell.column = column;
        }
    }
    for next in &rows[1..] {
        let base = held
            .line
            .0
            .iter()
            .map(|(_, text)| text.len())
            .sum::<usize>();
        held.line.0.extend(next.line.0.iter().cloned());
        held.links
            .extend(next.links.iter().cloned().map(|mut link| {
                link.start += base;
                link.end += base;
                link
            }));
        if let (RowKind::Table { cells, .. }, RowKind::Table { cells: added, .. }) =
            (&mut held.kind, &next.kind)
        {
            for cell in added {
                if let Some(last) = cells.last_mut().filter(|last| last.column == cell.column) {
                    let base = last
                        .line
                        .0
                        .iter()
                        .map(|(_, text)| text.len())
                        .sum::<usize>();
                    last.line.0.extend(cell.line.0.iter().cloned());
                    last.links
                        .extend(cell.links.iter().cloned().map(|mut link| {
                            link.start += base;
                            link.end += base;
                            link
                        }));
                } else {
                    cells.push(cell.clone());
                }
            }
        }
        held.part.end = next.part.end;
    }
    held
}

/// The screen rows one logical row takes. "screen" is the terminal's, not the
/// page's: a page lays its own rows out.
pub fn row(row: &Row, width: usize) -> Vec<Line> {
    let width = width.max(1);
    match &row.kind {
        RowKind::Rule => vec![Line::raw(Style::Accent, DASH.to_string().repeat(width))],
        RowKind::Queued { .. } => vec![ellipsis(&row.line, width)],
        _ => row_line(row).wrap(width),
    }
}
fn row_line(row: &Row) -> Line {
    let mut line = Line(Vec::new());
    match &row.kind {
        RowKind::List { depth, marker, .. } => {
            line.0
                .push((Style::Plain, "  ".repeat(usize::from(*depth))));
            if !marker.is_empty() {
                line.0.push((
                    Style::Accent,
                    if row.part.start == 0 {
                        marker.clone()
                    } else {
                        " ".repeat(columns(marker))
                    },
                ));
                line.0.push((Style::Plain, " ".into()));
            }
        }
        RowKind::Quote => line.0.push((Style::Secondary, "  ".into())),
        _ => {}
    }
    line.0.extend(row.line.0.iter().cloned());
    line
}

/// `line` in `width` columns, ending in ` …` when it is longer: a queued
/// prompt says it goes on without wrapping.
fn ellipsis(line: &Line, width: usize) -> Line {
    if columns(&line.text()) <= width {
        return line.clone();
    }
    // The marker needs one cell of its own and a space before it: a line too
    // narrow for both is cut, never widened past the frame.
    if width <= 2 {
        return line.clone().clip(width);
    }
    let mut short = line.clone().clip(width - 2);
    short.0.push((Style::Secondary, " \u{2026}".into()));
    short
}

/// A table's rows as one box: each column as wide as its widest cell, the
/// header row bold, a rule setting every row apart from the next, and a row
/// shorter than the rows beside it padded. A cell wider than its column wraps
/// inside it, so no text is dropped. The table is squeezed to `width`
/// columns; one with more columns than `width` can hold shows as it was
/// written.
pub fn table(rows: &[Row], width: usize) -> Vec<Line> {
    layout(rows, width).0
}
/// The same boxed table and the start of each logical row in it. A viewport
/// anchor must name its own row, not the start of the entire table run.
#[cfg(test)]
fn table_layout(rows: &[Row], width: usize) -> (Vec<Line>, Vec<usize>) {
    layout(rows, width)
}
struct CellScreen {
    column: usize,
    offset: usize,
    prefix: usize,
    screen: usize,
    bytes: std::rc::Rc<[usize]>,
}
struct TableLayout {
    lines: Vec<Line>,
    starts: Vec<usize>,
    cells: Vec<Vec<CellScreen>>,
}
#[derive(Debug, PartialEq, Eq)]
enum TableGeometry {
    Text,
    Boxed {
        identities: Vec<usize>,
        widths: Vec<usize>,
    },
}

fn table_columns(row: &Row) -> Option<Vec<(usize, usize)>> {
    match &row.kind {
        RowKind::Table { cells, .. } => Some(
            cells
                .iter()
                .map(|cell| (cell.column, columns(&cell.line.text())))
                .collect(),
        ),
        _ => None,
    }
}

fn table_geometry(rows: &[Row], width: usize) -> TableGeometry {
    let columns: Vec<_> = rows.iter().filter_map(table_columns).collect();
    column_geometry(columns.iter().map(Vec::as_slice), width)
}

fn column_geometry<'a>(
    rows: impl Iterator<Item = &'a [(usize, usize)]>,
    width: usize,
) -> TableGeometry {
    let mut maxima = std::collections::BTreeMap::<usize, usize>::new();
    for row in rows {
        for &(column, width) in row {
            let previous = maxima.entry(column).or_insert(0);
            *previous = (*previous).max(width);
        }
    }
    let (identities, mut widths): (Vec<_>, Vec<_>) = maxima.into_iter().unzip();
    let count = identities.len();
    // Never allocate a million empty columns for a source slice at column N.
    if count > width {
        return TableGeometry::Text;
    }
    // Preserve the shared water-level squeeze, including spare-cell ordering.
    let overhead = 4 + 3 * count.saturating_sub(1);
    let available = width.saturating_sub(overhead);
    if width < overhead || available < widths.iter().map(|width| (*width).min(CELL)).sum() {
        return TableGeometry::Text;
    }
    let (mut low, mut high) = (CELL, available);
    while low < high {
        let cap = low + (high - low).div_ceil(2);
        if widths.iter().map(|width| (*width).min(cap)).sum::<usize>() <= available {
            low = cap;
        } else {
            high = cap - 1;
        }
    }
    let wanted = widths.clone();
    for width in &mut widths {
        *width = (*width).min(low);
    }
    let mut spare = available.saturating_sub(widths.iter().sum());
    for (width, wanted) in widths.iter_mut().zip(wanted) {
        if spare > 0 && *width < wanted {
            *width += 1;
            spare -= 1;
        }
    }
    TableGeometry::Boxed { identities, widths }
}

/// One logical row, without table borders. Both the full/copy projection and
/// incremental cache use exactly this cell/fallback wrapping implementation.
fn table_row_layout(
    row: &Row,
    width: usize,
    geometry: &TableGeometry,
    requested: std::ops::Range<usize>,
) -> (Vec<Line>, Vec<CellScreen>, usize) {
    let RowKind::Table { cells, .. } = &row.kind else {
        unreachable!("table row layout")
    };
    let TableGeometry::Boxed { identities, widths } = geometry else {
        // An explicit whole-row fallback already owns its literal spans.
        // Production parsed tables have no raw-line copy, and continuations
        // must use cell seams rather than a possibly stale whole-row line.
        if row.part.total == 0 && row.line.0.iter().any(|(_, text)| !text.is_empty()) {
            let (lines, _) = row.line.wrap_map(width);
            let height = lines.len();
            let visible = lines
                .into_iter()
                .skip(requested.start)
                .take(requested.len())
                .collect();
            return (visible, Vec::new(), height);
        }
        let mut line = Line(Vec::new());
        let mut parts = Vec::new();
        for cell in cells {
            if cell.offset == 0 {
                line.0.push((Style::Plain, "| ".into()));
            }
            let prefix = line.0.iter().map(|(_, text)| text.len()).sum::<usize>();
            parts.push((cell.column, cell.offset, prefix));
            line.0.extend(cell.line.0.iter().cloned());
            let size = cell
                .line
                .0
                .iter()
                .map(|(_, text)| text.len())
                .sum::<usize>();
            if cell.offset + size == cell.total {
                line.0.push((Style::Plain, " ".into()));
            }
        }
        if row.part.end == row.part.total {
            line.0.push((Style::Plain, "|".into()));
        }
        let (lines, bytes) = line.wrap_map(width);
        let bytes: Rc<[usize]> = bytes.into();
        let maps = parts
            .into_iter()
            .map(|(column, offset, prefix)| CellScreen {
                column,
                offset,
                prefix,
                screen: 0,
                bytes: bytes.clone(),
            })
            .collect();
        let height = lines.len();
        let visible = lines
            .into_iter()
            .skip(requested.start)
            .take(requested.len())
            .collect();
        return (visible, maps, height);
    };
    let mut positions = Vec::new();
    let folded: Vec<Vec<Line>> = widths
        .iter()
        .enumerate()
        .map(
            |(slot, width)| match cells.iter().find(|cell| cell.column == identities[slot]) {
                Some(cell) => {
                    let (lines, bytes) = cell.line.wrap_map((*width).max(1));
                    positions.push(CellScreen {
                        column: cell.column,
                        offset: cell.offset,
                        prefix: 0,
                        screen: 0,
                        bytes: bytes.into(),
                    });
                    lines
                }
                None => vec![Line(Vec::new())],
            },
        )
        .collect();
    let height = folded.iter().map(Vec::len).max().unwrap_or(1);
    // Cell wrapping scratch is bounded by this resident logical row. Never
    // expand every padded screen row of a giant narrow cell just to measure
    // its height, or to paint a viewport-sized slice of it.
    let from = requested.start.min(height);
    let end = requested.end.min(height);
    let mut out = Vec::with_capacity(end.saturating_sub(from));
    for at in from..end {
        let mut line = Line::raw(Style::Plain, format!("{PIPE} "));
        for (column, width) in widths.iter().enumerate() {
            if column > 0 {
                line.0.push((Style::Plain, format!(" {PIPE} ")));
            }
            let held = folded[column].get(at);
            let shown = held.map(|cell| columns(&cell.text())).unwrap_or(0);
            if let Some(cell) = held {
                line.0.extend(cell.0.iter().cloned());
            }
            if shown < *width {
                line.0.push((Style::Plain, " ".repeat(width - shown)));
            }
        }
        line.0.push((Style::Plain, format!(" {PIPE}")));
        out.push(line);
    }
    (out, positions, height)
}

fn table_full_layout(rows: &[Row], width: usize) -> TableLayout {
    let geometry = table_geometry(rows, width);
    let widths = match &geometry {
        TableGeometry::Boxed { widths, .. } => Some(widths),
        TableGeometry::Text => None,
    };
    let body: Vec<_> = rows
        .iter()
        .filter(|row| matches!(row.kind, RowKind::Table { .. }))
        .collect();
    let mut out = Vec::new();
    let mut starts = Vec::new();
    let mut maps = Vec::new();
    if let Some(widths) = widths
        && !body.is_empty()
    {
        out.push(edge(widths, TOP));
    }
    for (index, row) in body.iter().enumerate() {
        starts.push(if index == 0 { 0 } else { out.len() });
        let (lines, mut cells, _) = table_row_layout(row, width, &geometry, 0..usize::MAX);
        for cell in &mut cells {
            cell.screen += out.len();
        }
        maps.push(cells);
        out.extend(lines);
        if let Some(widths) = widths {
            out.push(edge(
                widths,
                if index + 1 == body.len() {
                    BOTTOM
                } else {
                    MIDDLE
                },
            ));
        }
    }
    TableLayout {
        lines: out,
        starts,
        cells: maps,
    }
}

/// One rule of a table's box: each column as wide as it is, and `left`,
/// `cross` and `right` at its ends and between the columns, so the box's own
/// pipes line up through it.
fn edge(widths: &[usize], (left, cross, right): (char, char, char)) -> Line {
    let mut rule = String::new();
    rule.push(left);
    for (column, width) in widths.iter().enumerate() {
        if column > 0 {
            rule.push(cross);
        }
        rule.push_str(&DASH.to_string().repeat(width + 2));
    }
    rule.push(right);
    Line::raw(Style::Plain, rule)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line::Origin;

    fn plain(text: &str) -> Line {
        Line::raw(Style::Plain, text.into())
    }
    fn texts(rows: &[Line]) -> Vec<String> {
        rows.iter().map(Line::text).collect()
    }
    fn cell(text: &str) -> crate::line::Cell {
        plain(text).into()
    }
    fn table(id: u64, header: bool, cells: &[&str], raw: Line) -> Row {
        let cells = cells.iter().map(|text| cell(text)).collect();
        Row::new(id, RowKind::Table { header, cells }, raw)
    }
    fn para(id: u64, text: &str) -> Row {
        Row::new(id, RowKind::Paragraph, Line::new(Style::Plain, text))
    }
    fn sourced(mut row: Row, index: u64) -> Row {
        let source = Default::default();
        row.origin = Some(Origin {
            index,
            row: 0,
            part: 0,
            source,
        });
        row
    }
    /// The storage pieces of `row` under `budget`, numbered from one.
    fn pieces(row: Row, budget: usize) -> Vec<Row> {
        let mut body = Vec::new();
        crate::continuation::fragments(row, budget, None, None, |mut piece| {
            piece.id = body.len() as u64 + 1;
            body.push(piece);
        });
        body
    }
    fn soft(gap: &str, indent: usize) -> Option<CopyBreak> {
        let gap = gap.into();
        Some(CopyBreak { gap, indent })
    }

    #[test]
    fn table_anchors_name_each_literal_row_in_boxed_and_narrow_layouts() {
        let body = [
            table(1, true, &["head"], plain("header")),
            table(2, false, &["body"], plain("second")),
        ];
        let (boxed, starts) = table_layout(&body, 10);
        assert_eq!(starts, [0, 3]);
        assert_eq!(boxed[3].text(), "│ body │");
        let (narrow, starts) = table_layout(&body, 3);
        assert_eq!(starts, [0, 2]);
        assert_eq!(narrow[2].text(), "sec");
    }
    #[test]
    fn a_rule_takes_the_rows_width() {
        let rule = Row::new(0, RowKind::Rule, Line::raw(Style::Accent, "".into()));
        assert_eq!(texts(&rows(&[rule], 12)), ["\u{2500}".repeat(12)]);
    }

    #[test]
    fn a_queued_row_ends_in_an_ellipsis_unless_too_narrow_for_one() {
        let queued = |text: &str| {
            let line = Line::raw(Style::Accent, text.into());
            Row::new(0, RowKind::Queued { ordinal: None }, line)
        };
        let shown = texts(&rows(&[queued("\u{bb} a long queued prompt")], 12));
        assert_eq!(shown.len(), 1, "a queued row is one row");
        assert!(shown[0].ends_with(" \u{2026}"), "{shown:?}");
        assert_eq!(columns(&shown[0]), 12);
        for width in 1..=2 {
            let shown = texts(&rows(&[queued("a long queued prompt")], width));
            assert_eq!(shown.len(), 1);
            assert!(columns(&shown[0]) <= width, "{width}: {shown:?}");
            assert!(!shown[0].ends_with('\u{2026}'), "{width}: {shown:?}");
        }
    }

    #[test]
    fn a_table_is_one_box_with_a_rule_under_every_row() {
        let body = [
            table(0, true, &["name", "n"], plain("| name | n |")),
            table(1, false, &["a", "1"], plain("| a | 1 |")),
        ];
        let shown = texts(&rows(&body, 20));
        assert_eq!(
            shown,
            [
                "┌──────┬───┐",
                "│ name │ n │",
                "├──────┼───┤",
                "│ a    │ 1 │",
                "└──────┴───┘",
            ]
        );
        // A row too narrow for its columns shows as it was written.
        let body = [table(
            0,
            false,
            &["a", "b", "c", "d"],
            plain("| a | b | c | d |"),
        )];
        assert_eq!(texts(&rows(&body, 8)).concat(), "| a | b| c | d|");
    }

    #[test]
    fn a_table_keeps_its_borders_however_narrow_the_screen_is() {
        let body = [
            table(
                0,
                true,
                &["name", "state", "note"],
                plain("| name | state | note |"),
            ),
            table(
                1,
                false,
                &["parser", "done", "a long note that wraps"],
                plain("| parser | done | a long note |"),
            ),
        ];
        // Three columns need `4 + 3 + 6 = 13` cells for a box; below that the
        // rows show as they were written.
        for width in 13..=60 {
            let shown = texts(&rows(&body, width));
            assert!(
                shown.iter().all(|row| columns(row) <= width),
                "{width}: {shown:?}"
            );
            // Every row of the box is one width: the pipes line up through
            // the rows that wrap inside it.
            let wide = columns(&shown[0]);
            for row in &shown {
                assert_eq!(columns(row), wide, "{width}: a warped border: {shown:?}");
                if row.starts_with('\u{2502}') {
                    assert!(row.ends_with('\u{2502}'), "{width}: {row:?}");
                }
            }
            assert!(shown[0].starts_with('\u{250c}'), "{width}: {shown:?}");
            assert!(shown[1].starts_with('\u{2502}'), "{width}: {shown:?}");
            assert!(shown.len() > 4, "{width}: {shown:?}");
        }
        // A cell's words stay whole while its column can hold them, and its
        // text is all there however narrow it gets.
        let joined = texts(&rows(&body, 30)).join("\n");
        for word in ["parser", "done", "long", "note"] {
            assert!(joined.contains(word), "{word} at 30: {joined}");
        }
        // At a cell a column, the letters are all there, a row of each cell
        // at a time. Nothing is dropped for the box.
        let letters = |text: &str| -> String {
            let mut letters: Vec<char> = text.chars().filter(char::is_ascii_alphanumeric).collect();
            letters.sort_unstable();
            letters.into_iter().collect()
        };
        assert_eq!(
            letters(&texts(&rows(&body, 13)).join("")),
            letters("namestatenoteparserdonealongnotethatwraps")
        );
        // A cell wider than its column wraps inside it.
        let body = [table(
            0,
            false,
            &["one two three", "x"],
            plain("| one two three | x |"),
        )];
        let shown = texts(&rows(&body, 20));
        let joined = shown.join("\n");
        for word in ["one", "two", "three"] {
            assert!(joined.contains(word), "{joined}");
        }
        assert!(shown.iter().all(|row| columns(row) <= 20), "{shown:?}");
    }
    #[test]
    fn sparse_later_cell_has_no_invented_prefix_columns() {
        use crate::state::{Local, Program};
        use lh_core::projection::{self, Source};
        use lh_core::{conversation, record::Record, time::Moment};
        let text = format!("| a | {} | 中 |", "b".repeat(8192));
        let message = conversation::Message::text(conversation::Role::Assistant, text);
        let record = Record::Message {
            input: None,
            message,
        };
        let head = lh_core::Head {
            records: 1,
            total_records: 1,
            ..Default::default()
        };
        let mut core = crate::Core::new(Default::default(), 1024);
        core.seed_begin(&mut Local::default(), &head, &Program::default());
        core.seed_display(
            lh_core::wire::Recorded::from_record(&record).unwrap(),
            &head,
            0,
            Source::default(),
            Moment::default(),
        );
        core.seed_end(&head, None);
        let cells_of = |body: &[Row]| -> Vec<(usize, usize, String)> {
            let tables = body.iter().filter_map(|row| match &row.kind {
                RowKind::Table { cells, .. } => Some(cells),
                _ => None,
            });
            tables
                .flatten()
                .map(|cell| (cell.column, cell.offset, cell.line.text()))
                .collect()
        };
        let body = core.body.iter().cloned().collect::<Vec<_>>();
        assert_eq!(cells_of(&body), [(2, 0, "中".to_owned())]);
        assert_eq!(texts(&rows(&body, 20)), ["┌────┐", "│ 中 │", "└────┘"]);
        assert!(core.body_bytes <= 1024);
        // Restore actual prefix cells through a checked Record continuation,
        // not a second manually fabricated sparse layout. A larger bounded
        // canvas permits inspecting the complete 8199-byte logical row once.
        let mut seed = projection::Seed::new(head).unwrap();
        let mut prefix = crate::Core::new(Default::default(), 16 * 1024);
        prefix.seed_begin(&mut Local::default(), &seed.head, &Program::default());
        prefix.before_context(&core, core.origin().unwrap());
        let wire = lh_core::wire::Recorded::from_record(&record).unwrap();
        while let Some((index, offset)) = seed.pending() {
            let part = projection::fragment(&wire, [0, 0], index, Source::default(), offset);
            if let Some(record) = seed.push(part.unwrap()).unwrap() {
                let now = Moment::default();
                prefix.seed_display(record, &seed.head, index, Source::default(), now);
            }
        }
        prefix.seed_end(&seed.head, None);
        let mut restored = prefix.body.into_vec();
        restored.extend(core.body.iter().cloned());
        assert_eq!(
            cells_of(&[join(&restored)]),
            [
                (0, 0, "a".to_owned()),
                (1, 0, "b".repeat(8192)),
                (2, 0, "中".to_owned())
            ]
        );
        assert!(restored.iter().map(Row::bytes).sum::<usize>() <= 16 * 1024);
    }

    #[test]
    fn complete_split_table_preserves_utf8_spans_links_and_narrow_fallback() {
        use crate::markdown::Blocks;
        fn parsed(raw: &str) -> Row {
            let mut blocks = Blocks::default();
            let mut rows = blocks.push(raw, Style::Plain).unwrap();
            rows.extend(blocks.flush());
            sourced(rows.remove(0), 7)
        }
        let literal = parsed("|**é**|z|");
        let split = pieces(literal.clone(), 2);
        assert!(split.len() > 1);
        let projected = rows(&split, 2);
        assert_eq!(texts(&projected), ["|", "é", "|", "z", "|"]);
        assert_eq!(projected[1].0, [(Style::Bold, "é".to_owned())]);
        assert_eq!(projected, rows(&[literal], 2));
        let source = parsed("|  **é中**  | [名](https://fixture.test/é) |");
        let RowKind::Table { cells, .. } = &source.kind else {
            panic!("table")
        };
        assert_eq!(cells[0].line.0, [(Style::Bold, "é中".to_owned())]);
        assert_eq!(
            cells[1].line.0,
            [
                (Style::Plain, "名".to_owned()),
                (Style::Link, " (https://fixture.test/é)".to_owned()),
            ]
        );
        assert_eq!((cells[1].links[0].start, cells[1].links[0].end), (0, 3));
        assert_eq!(cells[1].links[0].href, "https://fixture.test/é");
        for raw in [
            "|  **é中**  | [名](https://fixture.test/é) |",
            "|*é*|`中`|tail|",
        ] {
            let source = parsed(raw);
            let split = pieces(source.clone(), 4);
            let joined = join(&split);
            let columns = |row: &Row| -> Vec<(usize, String)> {
                let RowKind::Table { cells, .. } = &row.kind else {
                    panic!("table");
                };
                cells.iter().map(|c| (c.column, c.line.text())).collect()
            };
            assert_eq!(columns(&joined), columns(&source));
            for width in [2, 8, 20, 80] {
                let whole = rows(std::slice::from_ref(&source), width);
                assert_eq!(rows(&split, width), whole, "{raw} at {width}");
            }
        }
    }

    #[test]
    fn long_word_viewport_keeps_sparse_piece_anchors_and_only_visible_lines() {
        let body = pieces(sourced(para(1, &"x".repeat(128 * 1024)), 7), 64 * 1024);
        assert_eq!(body.len(), 2);
        let mut cache = Cache::default();
        cache.sync(&body, 1);
        assert_eq!(cache.total(), 128 * 1024);
        assert_eq!(cache.starts(), [0, 64 * 1024]);
        assert_eq!(cache.groups.len(), 1);
        assert_eq!(cache.groups[0].offsets.len(), body.len());
        assert!(cache.groups[0].visible.is_none());
        for requested in [17..37, 65530..65550, 131052..131072] {
            let visible = cache.visible(&body, requested.clone());
            assert_eq!(visible.len(), requested.len());
            assert!(visible.iter().all(|line| line.text() == "x"));
            assert_eq!(cache.groups[0].visible.as_ref().unwrap().1, visible);
            assert_eq!(cache.groups[0].offsets.len(), 2);
        }
    }

    #[test]
    fn ranged_non_table_layout_preserves_clipped_piece_anchors_and_same_id_changes() {
        let quote = Line::raw(Style::Accent, "e".into())
            .and(Style::Bold, "\u{301} 中 👩\u{200d}💻 tail".into());
        for (kind, line) in [
            (
                RowKind::Paragraph,
                Line::new(Style::Plain, "ab    cd ef gh"),
            ),
            (RowKind::Paragraph, Line::new(Style::Plain, "  ab cd ef gh")),
            (RowKind::Quote, quote),
        ] {
            let mut body = pieces(sourced(Row::new(1, kind, line), 7), 4);
            for clipped in [false, true] {
                if clipped {
                    body.remove(0);
                }
                for width in [1, 2, 5, 12] {
                    let mut cache = Cache::default();
                    cache.sync(&body, width);
                    let height = cache.total();
                    for from in 0..height {
                        projection(&mut cache, &body, width, from..(from + 2).min(height));
                    }
                    let before = cache.wrapped;
                    let last = body.last_mut().unwrap();
                    for (_, text) in &mut last.line.0 {
                        *text = text.replace('h', "z");
                    }
                    last.line.0[0].0 = Style::Italic;
                    cache.sync(&body, width);
                    let height = cache.total();
                    projection(&mut cache, &body, width, height.saturating_sub(2)..height);
                    assert!(cache.wrapped > before, "same ids do not hide changed spans");
                    body.last_mut().unwrap().line.0[0].0 = Style::Bold;
                }
            }
        }
    }

    #[test]
    fn unchanged_trim_prepend_and_group_close_wrap_only_new_identities() {
        let mut body: Vec<_> = (1..=100).map(|id| para(id, "unchanged row")).collect();
        let mut cache = Cache::default();
        cache.sync(&body, 40);
        assert_eq!(cache.wrapped, 100);
        let visible = cache.visible(&body, 90..100);
        let baseline = cache.wrapped;
        cache.sync(&body, 40);
        assert_eq!(cache.visible(&body, 90..100), visible);
        assert_eq!(cache.wrapped, baseline, "spinner never rewraps the window");
        body.drain(..20);
        body.push(para(101, "new row"));
        cache.sync(&body, 40);
        let wrapped = cache.wrapped;
        assert_eq!(
            wrapped,
            baseline + 1,
            "full-window append/trim only wraps its new row"
        );
        body.insert(0, para(102, "read back"));
        cache.sync(&body, 40);
        let wrapped = cache.wrapped;
        assert_eq!(
            wrapped,
            baseline + 2,
            "prepend reuses every retained identity"
        );
        body[10] = para(103, "closed group");
        cache.sync(&body, 40);
        assert_eq!(
            cache.wrapped,
            baseline + 3,
            "only the replaced group rewraps"
        );
        cache.sync(&body, 20);
        let wrapped = cache.wrapped;
        assert_eq!(
            wrapped,
            baseline + 3 + body.len(),
            "resize reflows the window once"
        );
    }

    fn table_row(id: u64, text: &str) -> Row {
        let cells = vec![
            Line::new(Style::Plain, text).into(),
            Line::new(Style::Plain, "cell").into(),
        ];
        Row::new(
            id,
            RowKind::Table {
                header: false,
                cells,
            },
            Line(Vec::new()),
        )
    }
    fn tail(cache: &mut Cache, body: &[Row], width: usize) {
        let requested = cache.total().saturating_sub(5)..cache.total();
        projection(cache, body, width, requested);
    }
    fn whole(cache: &mut Cache, body: &[Row], width: usize) {
        let total = cache.total();
        projection(cache, body, width, 0..total);
    }
    fn projection(
        cache: &mut Cache,
        body: &[Row],
        width: usize,
        requested: std::ops::Range<usize>,
    ) {
        // The full projection/copy path is an independent uncached oracle.
        let (expected, starts) = layout(body, width);
        assert_eq!(cache.total(), expected.len());
        assert_eq!(cache.starts(), starts);
        assert_eq!(
            cache.visible(body, requested.clone()),
            expected[requested.clone()]
        );
        let retained: usize = (cache.groups.iter())
            .filter_map(|group| group.visible.as_ref())
            .map(|(_, lines)| lines.len())
            .sum();
        assert!(
            retained <= requested.len(),
            "only visible wrapped text is retained"
        );
    }
    /// A window of 100 equal table rows and a cache that drew its tail.
    fn warm_table() -> (Vec<Row>, Cache) {
        let body: Vec<_> = (1..=100).map(|id| table_row(id, "same")).collect();
        let mut cache = Cache::default();
        cache.sync(&body, 40);
        assert_eq!(cache.wrapped, body.len());
        tail(&mut cache, &body, 40);
        assert_eq!(cache.wrapped, body.len() + 2);
        assert_eq!(cache.total(), 201);
        let starts: Vec<_> = (0..100)
            .map(|index| if index == 0 { 0 } else { 2 * index + 1 })
            .collect();
        assert_eq!(cache.starts(), starts);
        assert_eq!(
            texts(&cache.visible(&body, 196..201)),
            [
                "├──────┼──────┤",
                "│ same │ cell │",
                "├──────┼──────┤",
                "│ same │ cell │",
                "└──────┴──────┘",
            ]
        );
        assert_eq!(cache.wrapped, body.len() + 2);
        (body, cache)
    }
    #[test]
    fn table_full_window_append_measures_and_materializes_only_the_new_row() {
        let (mut body, mut cache) = warm_table();
        let before = cache.wrapped;
        body.remove(0);
        body.push(table_row(101, "same"));
        cache.sync(&body, 40);
        assert_eq!(cache.wrapped, before + 1, "sync only measures the new row");
        tail(&mut cache, &body, 40);
        assert_eq!(cache.wrapped, before + 2, "visible only wraps the new row");
        let before = cache.wrapped;
        cache.sync(&body, 40);
        tail(&mut cache, &body, 40);
        assert_eq!(
            cache.wrapped, before,
            "quiet frames reuse content and borders"
        );
        // Every row shares this run's one metadata object, even after reuse.
        let geometry = cache.groups[0].table.as_ref().unwrap();
        let mut tables = cache
            .groups
            .iter()
            .map(|group| group.table.as_ref().unwrap());
        assert!(tables.all(|table| Arc::ptr_eq(geometry, table)));
    }
    #[test]
    fn table_head_trim_and_prepend_preserve_retained_row_layout_and_visible_cells() {
        let (mut body, mut cache) = warm_table();
        let before = cache.wrapped;
        body.drain(..20);
        cache.sync(&body, 40);
        assert_eq!(
            cache.wrapped, before,
            "trim changes borders, not retained cells"
        );
        tail(&mut cache, &body, 40);
        assert_eq!(
            cache.wrapped, before,
            "visible cells survive shifted source indices"
        );
        let (mut body, mut cache) = warm_table();
        let before = cache.wrapped;
        body.insert(0, table_row(0, "same"));
        cache.sync(&body, 40);
        assert_eq!(cache.wrapped, before + 1);
        tail(&mut cache, &body, 40);
        let wrapped = cache.wrapped;
        assert_eq!(
            wrapped,
            before + 1,
            "prepend does not rematerialize retained cells"
        );
    }
    #[test]
    fn table_geometry_change_invalidates_every_affected_row_and_no_other_table() {
        let mut body: Vec<_> = (1..=7).map(|id| table_row(id, "same")).collect();
        body[3] = para(4, "separate tables");
        let mut cache = Cache::default();
        cache.sync(&body, 40);
        whole(&mut cache, &body, 40);
        for (text, message) in [
            (
                "a much wider column",
                "only the first table's geometry changed",
            ),
            ("same", "removing the widest cell shrinks geometry too"),
        ] {
            let before = cache.wrapped;
            body[0] = table_row(1, text);
            cache.sync(&body, 40);
            assert_eq!(cache.wrapped, before + 3, "{message}");
            whole(&mut cache, &body, 40);
            assert_eq!(
                cache.wrapped,
                before + 6,
                "all three affected visible rows reflow"
            );
        }
        let before = cache.wrapped;
        cache.sync(&body, 2);
        let wrapped = cache.wrapped;
        assert_eq!(
            wrapped,
            before + body.len(),
            "width changes invalidate all metadata"
        );
        whole(&mut cache, &body, 2);
        assert_eq!(cache.wrapped, before + 2 * body.len());
    }
    #[test]
    fn adding_or_trimming_a_geometry_defining_row_reflows_the_retained_table() {
        let (mut body, mut cache) = warm_table();
        for change in ["append", "trim", "prepend"] {
            match change {
                "append" => body.push(table_row(101, "wider geometry")),
                "trim" => drop(body.pop()),
                _ => body.insert(0, table_row(0, "wider geometry")),
            }
            let before = cache.wrapped;
            cache.sync(&body, 40);
            let wrapped = cache.wrapped;
            assert_eq!(
                wrapped,
                before + body.len(),
                "{change} changes every retained row's geometry"
            );
            tail(&mut cache, &body, 40);
            assert_eq!(
                cache.wrapped,
                before + body.len() + 2,
                "{change} materializes only its two visible content rows"
            );
        }
    }
    #[test]
    fn same_id_cell_text_style_and_plain_text_changes_invalidate_only_that_row() {
        let (mut body, mut cache) = warm_table();
        let check = |body: &[Row], cache: &mut Cache, before| {
            cache.sync(body, 40);
            assert_eq!(cache.wrapped, before + 1);
            tail(cache, body, 40);
            assert_eq!(cache.wrapped, before + 2);
        };
        for style in [Style::Plain, Style::Bold] {
            let before = cache.wrapped;
            let RowKind::Table { cells, .. } = &mut body[99].kind else {
                panic!("table")
            };
            cells[0].line = Line::new(style, "tame");
            check(&body, &mut cache, before);
        }
        body.push(para(101, "old"));
        cache.sync(&body, 40);
        tail(&mut cache, &body, 40);
        let before = cache.wrapped;
        body.last_mut().unwrap().line =
            Line::new(Style::Plain, "replacement wraps over a narrow screen");
        check(&body, &mut cache, before);
    }
    #[test]
    fn sparse_column_identity_splits_and_merges_boxes_without_rewrapping_other_rows() {
        let sparse = |id| {
            let cell = crate::line::Cell {
                column: 7,
                offset: 3,
                total: 20,
                line: Line::new(Style::Plain, "same"),
                links: Vec::new(),
            };
            let kind = RowKind::Table {
                header: false,
                cells: vec![cell],
            };
            let mut row = Row::new(id, kind, Line(Vec::new()));
            row.part = crate::line::Part {
                start: 3,
                end: 7,
                total: 20,
            };
            row
        };
        let mut body = [sparse(1), sparse(2)];
        let mut cache = Cache::default();
        cache.sync(&body, 20);
        projection(&mut cache, &body, 20, 0..5);
        assert_eq!(cache.starts(), [0, 3]);
        for column in [8, 7] {
            let RowKind::Table { cells, .. } = &mut body[1].kind else {
                panic!("table")
            };
            cells[0].column = column;
            let before = cache.wrapped;
            cache.sync(&body, 20);
            let wrapped = cache.wrapped;
            assert_eq!(
                wrapped,
                before + 1,
                "only the changed column identity is measured"
            );
            assert_eq!(cache.total(), if column == 8 { 6 } else { 5 });
            whole(&mut cache, &body, 20);
            let wrapped = cache.wrapped;
            assert_eq!(
                wrapped,
                before + 2,
                "borders change without wrapping the first row"
            );
        }
    }
    #[test]
    fn literal_fallback_preserves_raw_spans_starts_and_same_id_invalidation() {
        let mut body = [
            table(1, false, &["head"], Line::new(Style::Accent, "header")),
            table(2, false, &["body"], Line::new(Style::Plain, "second")),
        ];
        let expected = vec![
            Line::new(Style::Accent, "hea"),
            Line::new(Style::Accent, "der"),
            Line::new(Style::Plain, "sec"),
            Line::new(Style::Plain, "ond"),
        ];
        let (lines, starts) = layout(&body, 3);
        assert_eq!(starts, [0, 2]);
        assert_eq!(lines, expected);
        let mut cache = Cache::default();
        cache.sync(&body, 3);
        assert_eq!(cache.starts(), [0, 2]);
        assert_eq!(cache.visible(&body, 0..4), expected);
        let before = cache.wrapped;
        body[1].line = Line::new(Style::Plain, "revise");
        cache.sync(&body, 3);
        assert_eq!(cache.wrapped, before + 1);
        assert_eq!(cache.starts(), [0, 2]);
        let shown = cache.visible(&body, 0..4);
        assert_eq!(shown[2].text(), "rev");
        assert_eq!(shown[3].text(), "ise");
        assert_eq!(cache.wrapped, before + 2);
    }
    #[test]
    fn continued_table_starts_keep_literal_boxed_and_narrow_piece_conventions() {
        let split = pieces(table_row(1, "abcd"), 4);
        assert_eq!(split.len(), 2);
        let mut body = split.clone();
        body.push(table_row(3, "same"));
        let mut cache = Cache::default();
        // Boxed first piece owns the top border (0), its next cell starts on
        // content row 1, and the next logical row starts at 3. Narrow fallback
        // instead maps that next cell to row 4 and the next logical row to 7.
        for (width, whole_starts, trimmed) in [(40, [0, 1, 3], [0, 3]), (2, [0, 4, 7], [0, 4])] {
            let mut check = |body: &[Row], starts: &[usize]| {
                cache.sync(body, width);
                assert_eq!(cache.starts(), starts);
                assert_eq!(layout(body, width).1, starts);
                whole(&mut cache, body, width);
            };
            check(&body, &whole_starts);
            body.remove(0);
            check(&body, &trimmed);
            body.insert(0, split[0].clone());
            check(&body, &whole_starts);
        }
    }
    #[test]
    fn split_table_rows_keep_piece_anchors_across_trim_prepend_fallback_and_resize() {
        let split = pieces(table_row(1, "é中 alpha beta gamma"), 4);
        assert!(split.len() > 2);
        let mut body = split.clone();
        body.push(table_row(100, "same"));
        let mut cache = Cache::default();
        for width in [40, 2, 12] {
            cache.sync(&body, width);
            whole(&mut cache, &body, width);
            let before = cache.wrapped;
            body.remove(0);
            cache.sync(&body, width);
            let measured = cache.wrapped;
            assert!(measured > before, "a changed continued row is remeasured");
            whole(&mut cache, &body, width);
            assert!(
                cache.wrapped > measured,
                "its visible content is also rematerialized"
            );
            body.insert(0, split[0].clone());
            cache.sync(&body, width);
            whole(&mut cache, &body, width);
            let before = cache.wrapped;
            cache.sync(&body, width);
            whole(&mut cache, &body, width);
            let wrapped = cache.wrapped;
            assert_eq!(
                wrapped, before,
                "stable split rows reuse their metadata and visible text"
            );
        }
    }
    #[test]
    fn table_viewport_materialization_retains_only_requested_lines_even_for_one_tall_row() {
        let body = [table_row(1, &"a ".repeat(4096))];
        let mut cache = Cache::default();
        cache.sync(&body, 12);
        let total = cache.total();
        assert!(total > 100);
        let retained = |cache: &Cache| cache.groups[0].visible.as_ref().unwrap().1.len();
        projection(&mut cache, &body, 12, 10..15);
        assert_eq!(retained(&cache), 5);
        let before = cache.wrapped;
        projection(&mut cache, &body, 12, 11..13);
        assert_eq!(
            cache.wrapped, before,
            "a subset uses retained lines without wrapping"
        );
        assert_eq!(retained(&cache), 2);
        projection(&mut cache, &body, 12, total - 3..total);
        assert_eq!(cache.wrapped, before + 1);
        assert_eq!(
            retained(&cache),
            2,
            "the bottom border owns no wrapped text"
        );
    }

    #[test]
    fn a_large_word_copy_keeps_only_selected_wraps_and_sparse_piece_anchors() {
        let size = 1024 * 1024;
        let body = pieces(sourced(para(1, &"x".repeat(size)), 7), 64 * 1024);
        assert_eq!(body.len(), 16);
        let seam = size - 64 * 1024;
        let selected = [Some((15, 64 * 1024 - 1)), Some((16, 0))];
        let layout = CopyLayout::new(&body, 1, &selected, 0..body.len());
        assert_eq!(layout.offsets.len(), body.len());
        assert_eq!(layout.materialized, selected.len());
        assert_eq!(layout.lines.len(), selected.len());
        assert_eq!(layout.lines.capacity(), selected.len());
        assert_eq!(layout.lines[0], (seam - 1, seam - 1..seam));
        assert_eq!(layout.lines[1], (seam, seam..seam + 1));
        assert_eq!(copy_breaks(&body, 1, &selected), [None, soft("", 0)]);
    }

    #[test]
    fn disjoint_selected_wraps_do_not_materialize_the_unselected_gap() {
        let body = [para(1, &"x".repeat(64))];
        let selected = [Some((1, 1)), Some((1, 2)), Some((1, 61)), Some((1, 62))];
        let layout = CopyLayout::new(&body, 1, &selected, 0..1);
        assert_eq!(layout.materialized, selected.len());
        assert_eq!(layout.lines.len(), selected.len());
        let screens: Vec<_> = layout.lines.iter().map(|(screen, _)| *screen).collect();
        assert_eq!(screens, [1, 2, 61, 62]);
        assert_eq!(
            copy_breaks(&body, 1, &selected),
            [None, soft("", 0), None, soft("", 0)]
        );
    }

    #[test]
    fn copy_keeps_cross_style_unicode_clusters_hanging_indent_and_piece_seams() {
        let line = plain("  ")
            .and(Style::Accent, "e".into())
            .and(Style::Bold, "\u{301}x y".into());
        let source = sourced(Row::new(1, RowKind::Paragraph, line), 1);
        let expected = [None, soft(" ", 2)];
        let whole = copy_breaks(
            std::slice::from_ref(&source),
            4,
            &[Some((1, 0)), Some((1, 1))],
        );
        assert_eq!(whole, expected);
        let body = pieces(source, 4);
        assert!(body.len() > 1);
        let (_, offsets, height) = cached_layout(&body, 4, None, 0..0);
        assert_eq!(height, 2);
        let selected: Vec<_> = (0..height)
            .map(|screen| {
                let at = offsets
                    .partition_point(|start| *start <= screen)
                    .saturating_sub(1);
                Some((body[at].id, screen - offsets[at]))
            })
            .collect();
        assert_eq!(copy_breaks(&body, 4, &selected), expected);
    }
    /// The screen row each literal source start falls on, and a selection of
    /// `count` of them keyed by the piece that holds each start.
    fn selection(body: &[Row], starts: &[usize], count: usize) -> Vec<Option<(u64, usize)>> {
        let anchor = |byte: u64| {
            starts
                .partition_point(|start| *start <= byte as usize)
                .saturating_sub(1)
        };
        (starts[..count].iter().enumerate())
            .map(|(screen, start)| {
                let at = body
                    .iter()
                    .rposition(|row| row.part.start <= *start as u64)
                    .unwrap();
                Some((body[at].id, screen - anchor(body[at].part.start)))
            })
            .collect()
    }
    fn anchors(body: &[Row], starts: &[usize]) -> Vec<usize> {
        let anchor = |byte: u64| {
            starts
                .partition_point(|start| *start <= byte as usize)
                .saturating_sub(1)
        };
        body.iter().map(|row| anchor(row.part.start)).collect()
    }
    #[test]
    fn overflowing_source_gaps_survive_sparse_copy_styles_indent_and_fragmentation() {
        let styled = Line::raw(Style::Accent, "ab ".into())
            .and(Style::Bold, "   c".into())
            .and(Style::Italic, "d ef".into());
        let cluster = plain("  ")
            .and(Style::Accent, "e".into())
            .and(Style::Bold, "\u{301}    x ".into())
            .and(Style::Italic, "y".into());
        for (line, width, indent, starts) in [
            (plain("ab    cd ef"), 4, 0, [0, 6, 9]),
            (styled, 4, 0, [0, 6, 9]),
            (plain("  ab    cd ef"), 4, 2, [0, 8, 11]),
            (cluster, 3, 2, [0, 9, 11]),
        ] {
            let source = sourced(Row::new(1, RowKind::Paragraph, line), 1);
            let expected = [None, soft("    ", indent), soft(" ", indent)];
            let keys = [Some((1, 0)), Some((1, 1)), Some((1, 2))];
            assert_eq!(
                copy_breaks(std::slice::from_ref(&source), width, &keys),
                expected
            );
            for budget in [4, 7] {
                let body = pieces(source.clone(), budget);
                assert!(body.len() > 1);
                // Literal source starts above, not the implementation's wrap
                // map, determine both source owners and their screen offsets.
                let selected = selection(&body, &starts, 3);
                let layout = CopyLayout::new(&body, width, &selected, 0..body.len());
                assert_eq!(layout.offsets, anchors(&body, &starts));
                assert_eq!(layout.lines.len(), 3);
                assert_eq!(layout.materialized, 3);
                assert_eq!(copy_breaks(&body, width, &selected), expected);
            }
        }
    }

    #[test]
    fn overwide_leading_gaps_keep_actual_source_anchors_and_sparse_copy() {
        let secondary = || Line::raw(Style::Secondary, "  ".into());
        let words = secondary()
            .and(Style::Accent, "   a".into())
            .and(Style::Bold, "b c".into())
            .and(Style::Italic, "d ef".into());
        let cluster = secondary()
            .and(Style::Accent, "   e".into())
            .and(Style::Bold, "\u{301} x ".into())
            .and(Style::Italic, "y".into());
        for (line, width, expected, starts) in [
            (
                Line::new(Style::Plain, "     ab cd"),
                4,
                &["ab", "cd"][..],
                &[5, 8][..],
            ),
            (words, 4, &["ab", "cd", "ef"], &[5, 8, 11]),
            (cluster, 0, &["e\u{301}", "x", "y"], &[5, 9, 11]),
        ] {
            let source = sourced(Row::new(1, RowKind::Paragraph, line), 1);
            for budget in [usize::MAX, 4, 7] {
                let body = pieces(source.clone(), budget);
                if budget != usize::MAX {
                    assert!(body.len() > 1);
                }
                // Literal source starts resolve seams even within the omitted
                // prefix: every seam below the first start belongs to row 0.
                let anchors = anchors(&body, starts);
                let (full, offsets) = layout(&body, width);
                assert_eq!(texts(&full), expected);
                assert_eq!(offsets, anchors);
                let mut cache = Cache::default();
                cache.sync(&body, width);
                assert_eq!(cache.total(), expected.len());
                assert_eq!(cache.starts(), anchors);
                assert_eq!(cache.groups.len(), 1);
                assert_eq!(cache.groups[0].offsets.len(), body.len());
                assert!(cache.groups[0].visible.is_none());
                let visible = cache.visible(&body, 0..2);
                assert_eq!(visible, full[..2]);
                assert_eq!(cache.groups[0].visible.as_ref().unwrap().1.len(), 2);
                let selected = selection(&body, starts, 2);
                let copied = CopyLayout::new(&body, width, &selected, 0..body.len());
                assert_eq!(copied.offsets, anchors);
                assert_eq!(copied.materialized, 2);
                assert_eq!(copied.lines.capacity(), 2);
                let lines: Vec<_> = (starts.iter().zip(expected).take(2).enumerate())
                    .map(|(screen, (start, text))| (screen, *start..*start + text.len()))
                    .collect();
                assert_eq!(copied.lines, lines);
                let breaks = copy_breaks(&body, width, &selected);
                assert_eq!(breaks, [None, soft(" ", 0)]);
                let gap = &breaks[1].as_ref().unwrap().gap;
                let joined = format!("{}{}{}", visible[0].text(), gap, visible[1].text());
                assert_eq!(joined, expected[..2].join(" "));
            }
        }
    }

    #[test]
    fn selection_joins_words_with_their_gap_but_not_hard_or_table_rows() {
        let body = [
            para(1, "first second"),
            para(2, "abcdefghij"),
            para(3, "hard"),
            table(4, false, &["first second"], plain("")),
        ];
        let keys = [(1, 0), (1, 1), (2, 0), (2, 1), (3, 0), (4, 0), (4, 1)].map(Some);
        let breaks = [None, soft(" ", 0), None, soft("", 0), None, None, None];
        assert_eq!(copy_breaks(&body, 6, &keys), breaks);
        // A soft wrap omits generated hanging indent.
        let body = [para(1, "  first second")];
        assert_eq!(
            copy_breaks(&body, 8, &[Some((1, 0)), Some((1, 1))]),
            [None, soft(" ", 2)]
        );
    }

    #[test]
    fn selection_crosses_storage_pieces_without_inventing_a_hard_break() {
        let mut body = [para(1, "first "), para(2, "second")];
        for (index, row) in body.iter_mut().enumerate() {
            let start = index as u64 * 6;
            *row = sourced(row.clone(), 1);
            row.origin.as_mut().unwrap().part = start;
            row.part = crate::line::Part {
                start,
                end: start + 6,
                total: 12,
            };
        }
        assert_eq!(
            copy_breaks(&body, 6, &[Some((1, 0)), Some((2, 0))]),
            [None, soft(" ", 0)]
        );
    }
}
