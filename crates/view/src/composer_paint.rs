//! A composer viewport with one border row and caller-owned badge spans.
use crate::composer::{Composer, Laid};
use lh_front::{
    Line,
    line::{Span, Style},
    source::RowSource,
    width::columns,
};
use std::sync::Arc;

/// Painted composer rows and a caret relative to the whole frame, including its border.
#[derive(Debug, PartialEq, Eq)]
pub struct Painted {
    pub lines: Vec<Line>,
    /// The display columns taken by the visible left badge.
    pub badge: usize,
    pub cursor: Option<(u16, u16)>,
}

/// The composer at the bottom of a screen: what it needs, up to a third of
/// the `height` there is, and one row at least. Its border comes first, and
/// the caller places the rows above it.
pub fn bottom(
    composer: &mut Composer,
    width: u16,
    height: u16,
    left: &Line,
    right: &Line,
) -> Painted {
    let most = (height / 3).max(1);
    let laid = composer.lay(width, most);
    let rows = u16::try_from(laid.total_rows)
        .unwrap_or(most)
        .clamp(1, most);

    let mut block = paint(&laid, width, rows, left, right);
    if height < 2 {
        let clipped = usize::from(height);

        block.lines.drain(..block.lines.len() - clipped);
        block.cursor = block
            .cursor
            .filter(|_| height == 1)
            .map(|(_, col)| (0, col));
        block.badge = 0;
    }

    block
}

/// Paint exactly one border plus rows prompt lines, using the geometry passed to Composer::lay.
/// The right badge has priority; shorten the left with an ellipsis before clipping the right.
pub fn paint(laid: &Laid, width: u16, rows: u16, left: &Line, right: &Line) -> Painted {
    let mut lines = Vec::with_capacity(usize::from(rows) + 1);
    let counts = counts(laid, rows);
    let (border, badge) = border(usize::from(width), left, right, counts.as_ref());
    lines.push(border);
    lines.extend(
        laid.lines
            .iter()
            .take(usize::from(rows))
            .cloned()
            // A line that draws nothing has no columns to cut, and keeps the
            // name a copy of an empty line reaches it by.
            .map(|line| match line.text().is_empty() {
                true => line,
                false => line.clip(usize::from(width)),
            }),
    );
    lines.resize_with(usize::from(rows) + 1, Line::default);
    let cursor = laid
        .cursor
        .filter(|&(row, column)| row < rows && column < width)
        .map(|(row, column)| (row + 1, column));

    Painted {
        lines,
        cursor,
        badge,
    }
}

/// The columns of letters a badge that is cut keeps at least.
const KEPT: usize = 3;

/// The columns the left of the border has once `right` is painted: one rule
/// stands between the two where both are said.
pub(crate) fn left_room(width: usize, right: &Line) -> usize {
    let right_width = columns(&right.text());

    width.saturating_sub(right_width + usize::from(right_width > 0))
}

/// What a left says cut to `room` columns: its head and a mark where it is
/// cut. Cut down to a letter or two it says nothing, and the rule has its
/// place.
fn cut(line: Line, room: usize) -> Line {
    if columns(&line.text()) <= room {
        return line;
    }

    let head = line.clip(room.saturating_sub(1));
    let mut letters = head.text();
    letters.retain(char::is_alphanumeric);

    match columns(&letters) >= KEPT {
        true => head.and(Style::Muted, "…".into()),
        false => Line::default(),
    }
}

/// What the draft's border says of the rows it keeps out of sight, above
/// and below: what was lost, and nothing where all of them show. The count
/// stands against the fill that frames it, and each number against its mark.
fn counts(laid: &Laid, rows: u16) -> Option<Line> {
    let shown = laid.lines.len().min(usize::from(rows));
    let above = laid.scroll;
    let below = laid.total_rows.saturating_sub(laid.scroll + shown);

    let text = match (above, below) {
        (0, 0) => return None,
        (0, below) => format!("↓{below}"),
        (above, 0) => format!("↑{above}"),
        (above, below) => format!("↑{above} ↓{below}"),
    };

    Some(Line::new(Style::Muted, &text))
}

/// Fill the border between styled badges, never splitting a badge's display cluster.
fn border(width: usize, left: &Line, right: &Line, counts: Option<&Line>) -> (Line, usize) {
    let right = right.clone().clip(width);
    let right_width = columns(&right.text());
    let room = left_room(width, &right);
    let mut left = cut(left.clone(), room);

    let badge = columns(&left.text());
    let gap = width.saturating_sub(badge + right_width);
    // A count the row cannot hold whole is not drawn, and neither is one
    // that would leave no rule around it: a rule on each side is two cells
    // beside the count itself, and the fill is already the frame.
    let counts = counts.filter(|counts| columns(&counts.text()) + 2 <= gap);
    let taken = counts.as_ref().map_or(0, |counts| columns(&counts.text()));
    let before = gap.saturating_sub(taken) / 2;
    let after = gap.saturating_sub(taken) - before;

    left = left.and(Style::Chrome, "─".repeat(before));
    if let Some(counts) = counts {
        left.spans.extend(counts.spans.iter().cloned());
    }
    left = left.and(Style::Chrome, "─".repeat(after));
    left.spans.extend(right.spans);

    (named(left), badge)
}

/// Name the border's text for a copy: every span that is not a rule, a frame
/// or the fill is one item of what the border says, and the border is one row
/// of the screen.
///
/// What is named is the words of an item and no cell of the space that holds
/// it off its neighbour: those spaces are the border's own padding, drawn but
/// never copied. The row's text keeps one space between two items, so a drag
/// across the border reads as the line it is.
fn named(line: Line) -> Line {
    let words: Vec<&str> = line
        .spans
        .iter()
        .filter(|span| span.style != Style::Chrome)
        .map(|span| span.text.trim())
        .filter(|text| !text.is_empty())
        .collect();
    let text = words.join(" ");
    if text.is_empty() {
        return line;
    }

    let row = Arc::new(RowSource::own(text));
    let mut at = 0;
    let mut spans = Vec::with_capacity(line.spans.len() + words.len());
    for span in line.spans {
        let words = match span.style {
            Style::Chrome => "",
            _ => span.text.trim(),
        };
        if words.is_empty() {
            spans.push(Span::of(span.style, span.text));

            continue;
        }

        let from = span.text.len() - span.text.trim_start().len();
        let to = from + words.len();
        if from > 0 {
            spans.push(Span::of(span.style, span.text[..from].to_owned()));
        }
        spans.push(Span::at(span.style, words.to_owned(), &row, at));
        if to < span.text.len() {
            spans.push(Span::of(span.style, span.text[to..].to_owned()));
        }
        at += words.len() as u32 + 1;
    }

    Line { spans, ..line }
}
