//! A composer viewport with one border row and caller-owned badge spans.
use crate::composer::{Composer, Laid};
use lh_front::{
    Line,
    line::Style,
    source::{RowSource, Slot},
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
    let mut left = left.clone();

    if columns(&left.text()) > room {
        left = left.clip(room.saturating_sub(1));

        // Cut down to a letter or two, it says nothing: the rule has its
        // place.
        let mut letters = left.text();
        letters.retain(char::is_alphanumeric);

        left = match columns(&letters) >= KEPT {
            true => left.and(Style::Muted, "…".into()),
            false => Line::default(),
        };
    }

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
/// or the fill is the border's own text, taken in the order it says them, so
/// a drag across the border copies what it says and never a cell of a rule.
fn named(mut line: Line) -> Line {
    let mut text = String::new();
    for span in &line.spans {
        if span.style != Style::Chrome {
            text.push_str(&span.text);
        }
    }
    if text.is_empty() {
        return line;
    }

    let row = Arc::new(RowSource::own(text));
    let mut at = 0;
    for span in &mut line.spans {
        if span.style == Style::Chrome {
            continue;
        }
        span.slot = Some(Slot {
            row: row.clone(),
            at,
        });
        at += span.text.len() as u32;
    }

    line
}
