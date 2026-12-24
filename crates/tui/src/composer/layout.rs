//! The old prompt's word preflight and source-side caret seams, using display clusters.
use lh_front::{
    Line,
    line::{Span, Style},
    source::{RowSource, Slot},
    width::{clusters, columns},
};
use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

pub(super) struct Row {
    pub line: Line,
    start: usize,
    end: usize,
    marks: Vec<(usize, usize, usize)>,
    /// Where the row's span starts in the logical line's own text.
    offset: Option<u32>,
}

impl Row {
    /// Begin a visual row at a whole source-cluster seam.
    fn new(start: usize) -> Self {
        Self {
            line: Line::default(),
            start,
            end: start,
            marks: Vec::new(),
            offset: None,
        }
    }

    /// Keep the byte length and display column of the row's current gap.
    fn gap(&self) -> (usize, usize) {
        let bytes = self.line.spans.first().map_or(0, |span| span.text.len());
        (bytes, self.marks.len())
    }

    /// Drop the gap that moved with its following word, preserving source caret positions.
    fn cut(&mut self, (bytes, marks): (usize, usize)) {
        if let Some(mark) = self.marks.get(marks) {
            self.end = mark.0;
        }
        if bytes == 0 {
            self.line.spans.clear();
            self.offset = None;
        } else if let Some(span) = self.line.spans.first_mut() {
            span.text.truncate(bytes);
        }
        self.marks.truncate(marks);
    }

    /// Append one display cluster to the row's contiguous span.
    fn push(&mut self, start: u32, cell: &str) {
        if let Some(span) = self.line.spans.first_mut() {
            span.text.push_str(cell);
        } else {
            self.offset = Some(start);
            self.line.spans.push(Span::of(Style::Prompt, cell));
        }
    }

    /// The bytes of the source the row draws.
    pub(super) fn source(&self) -> Range<usize> {
        self.start..self.end
    }

    /// The row with what it draws of the source's `marked` ranges in `style`:
    /// a word broken over two rows is marked in both.
    pub(super) fn marked(self, marked: &[Range<usize>], style: Style) -> Line {
        let mut line = self.line.clone();

        for range in marked {
            let from = range.start.max(self.start);
            let to = range.end.min(self.end);

            if from < to {
                line = line.restyle(self.column(from), self.column(to), style);
            }
        }
        line
    }

    /// Find a source caret's column without splitting a display cluster.
    fn column(&self, at: usize) -> usize {
        let mut cursor = 0;
        for &(offset, column, cells) in &self.marks {
            if offset >= at {
                return column;
            }
            cursor = column + cells;
        }
        cursor
    }
}

/// Name the rows of one logical line by the line they draw, each at the byte
/// of the line it starts: a soft wrap is a row of the line, not a line of its
/// own, so joining the rows of one line back never makes a break of a wrap.
fn name(drawn: Vec<Row>, text: &str, index: &mut u32) -> Vec<Row> {
    let source = Arc::new(RowSource::own(text).at(*index));
    *index += 1;
    let mut named = Vec::with_capacity(drawn.len());

    for mut row in drawn {
        if let (Some(span), Some(at)) = (row.line.spans.first_mut(), row.offset) {
            span.slot = Some(Slot {
                row: source.clone(),
                at,
            });
        }
        // A line with nothing in it draws no text at all, and draws nothing a
        // copy could find: the row it is keeps its name in a span of no columns.
        if row.line.spans.is_empty() {
            row.line.spans.push(Span::at(Style::Chrome, "", &source, 0));
        }
        named.push(row);
    }

    named
}

/// Escape source controls and bidi; an unrepresentable wide cluster uses one replacement cell.
fn shown(cluster: &str, width: usize) -> String {
    let text = Line::new(Style::Prompt, cluster).text();
    if columns(&text) > width {
        "�".into()
    } else {
        text
    }
}

/// Materialize at most PROMPT_LIMIT + 1 rows and cluster marks from the bounded source.
pub(super) fn rows(text: &str, width: usize) -> Vec<Row> {
    let mut rows = Vec::new();
    // The rows of the line being drawn: the line is what names them, so it
    // is known whole before the first of them takes its name.
    let mut drawn = Vec::new();
    let mut row = Row::new(0);
    let mut used = 0;
    let mut gap = None;
    let mut index = 0;
    // The line the row draws, escaped as it is drawn, and the row's number.
    let mut line = String::new();
    let mut number = 0;

    for cluster in clusters(text) {
        let at = index;
        index += cluster.len();
        if cluster.ends_with('\n') {
            drawn.push(row);
            rows.extend(name(std::mem::take(&mut drawn), &line, &mut number));
            row = Row::new(index);
            line.clear();
            used = 0;
            gap = None;
            continue;
        }
        let space = cluster == " ";
        if !space && let Some(before_word) = gap.filter(|(_, marks)| *marks > 0) {
            let mut remaining = width.saturating_sub(used);
            let overflow = clusters(&text[at..])
                .take_while(|part| !matches!(*part, " " | "\n" | "\r\n"))
                .any(|part| {
                    let cells = columns(&shown(part, width));
                    if cells > remaining {
                        return true;
                    }
                    remaining -= cells;
                    false
                });
            if overflow {
                row.cut(before_word);
                drawn.push(row);
                row = Row::new(at);
                used = 0;
                gap = None;
            }
        }
        let (cell, cells) =
            if cluster.len() == 1 && (0x20..=0x7e).contains(&cluster.as_bytes()[0]) && width >= 1 {
                (Cow::Borrowed(cluster), 1)
            } else {
                let cell = shown(cluster, width);
                let cells = columns(&cell);
                (Cow::Owned(cell), cells)
            };
        // The line keeps every cluster the source has, drawn here or moved to
        // the row below: what a copy joins back is the line as it was typed.
        let start = line.len() as u32;
        line.push_str(&cell);
        if space {
            if used + cells > width {
                continue;
            }
            if gap.is_none() {
                gap = Some(row.gap());
            }
        } else if used + cells > width && used > 0 {
            if let Some(gap) = gap.take() {
                row.cut(gap);
            }
            drawn.push(row);
            row = Row::new(at);
            used = 0;
        }
        if !space {
            gap = None;
        }
        row.marks.push((at, used, cells));
        row.end = index;
        row.push(start, &cell);
        used += cells;
    }
    drawn.push(row);
    rows.extend(name(drawn, &line, &mut number));
    // A row of no columns past an exactly full line holds the caret, and
    // nothing of the text: it takes no name.
    if used == width {
        rows.push(Row::new(text.len()));
    }
    rows
}

/// Locate soft-wrap seams on the following row and keep exact-width end carets on screen.
pub(super) fn position(rows: &[Row], at: usize, width: usize) -> (usize, usize) {
    let mut position = (0, 0);
    for (index, row) in rows.iter().enumerate() {
        if row.start <= at {
            position = (index, row.column(at));
        }
    }
    if position.1 >= width {
        if position.0 + 1 < rows.len() {
            (position.0 + 1, 0)
        } else {
            (position.0, width - 1)
        }
    } else {
        position
    }
}

/// Choose the furthest caret not beyond `column` on visual row `target`.
pub(super) fn offset(rows: &[Row], target: usize, column: usize, width: usize) -> usize {
    let row = &rows[target];
    let mut offset = row.start;
    for &(at, cell, _) in &row.marks {
        if cell > column || cell >= width {
            break;
        }
        offset = at;
    }
    let end_column = row.column(row.end);
    let soft_seam = rows
        .get(target + 1)
        .is_some_and(|next| next.start == row.end);
    if !soft_seam && end_column <= column && end_column < width {
        offset = row.end;
    }
    offset
}

/// Choose the furthest caret not beyond the preferred column on the adjacent visual row.
pub(super) fn vertical(
    rows: &[Row],
    row: usize,
    column: usize,
    down: bool,
    width: usize,
) -> Option<usize> {
    let target = if down {
        (row + 1 < rows.len()).then_some(row + 1)?
    } else {
        row.checked_sub(1)?
    };
    Some(offset(rows, target, column, width))
}
