//! A composer viewport with one border row and caller-owned badge spans.
use crate::composer::Laid;
use lh_front::{Line, line::Style, width::columns};

/// Painted composer rows and a caret relative to the whole frame, including its border.
#[derive(Debug, PartialEq, Eq)]
pub struct Painted {
    pub lines: Vec<Line>,
    /// The display columns taken by the visible left badge.
    pub badge: usize,
    pub cursor: Option<(u16, u16)>,
}

/// Paint exactly one border plus rows prompt lines, using the geometry passed to Composer::lay.
/// The right badge has priority; shorten the left with an ellipsis before clipping the right.
pub fn paint(laid: &Laid, width: u16, rows: u16, left: &Line, right: &Line) -> Painted {
    let mut lines = Vec::with_capacity(usize::from(rows) + 1);
    let (border, badge) = border(usize::from(width), left, right);
    lines.push(border);
    lines.extend(
        laid.lines
            .iter()
            .take(usize::from(rows))
            .cloned()
            .map(|line| line.clip(usize::from(width))),
    );
    lines.resize_with(usize::from(rows) + 1, || Line(Vec::new()));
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

/// Fill the border between styled badges, never splitting a badge's display cluster.
fn border(width: usize, left: &Line, right: &Line) -> (Line, usize) {
    let right = right.clone().clip(width);
    let right_width = columns(&right.text());
    let left_room = width.saturating_sub(right_width + usize::from(right_width > 0));
    let mut left = left.clone();
    if columns(&left.text()) > left_room {
        left = left.clip(left_room.saturating_sub(1));
        if left_room > 0 {
            left = left.and(Style::Secondary, "…".into());
        }
    }
    let badge = columns(&left.text());
    let gap = width.saturating_sub(badge + right_width);
    left = left.and(Style::Secondary, "─".repeat(gap));
    left.0.extend(right.0);
    (left, badge)
}
