//! What a press on the history begins: a click, or a drag that selects.
//!
//! A press arms; nothing happens until the button comes up. A release where
//! it went down is a click, and a click on the head of a block that folds
//! folds it — once, because the press folded nothing of its own. A release
//! anywhere else copies what the drag crossed, which is why the fold waits:
//! a drag that begins on a head row selects from it instead.
//!
//! A selection is anchored to text, never to the screen (see [`selection`]),
//! so a streamed delta, a rewrap or an auto-scrolled page under the pointer
//! never moves what the person is holding.
use super::{App, Intent};
use crate::{
    command::{Action, Way},
    outline::Part,
    page, selection,
    selection::Half,
};
use lh_front::source;
use std::sync::Arc;

/// How long after a press a second one on the same cell makes a double click,
/// and a third a triple. The clock is the one `handle` is given.
pub(super) const CLICK_MS: u64 = 400;

/// How often a drag held past the edge of the history takes one more row.
pub(super) const EDGE_MS: u64 = 60;

/// What the button went down on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// A row of the history's text: the selection begins here.
    Text(selection::Point),
    /// A block row that draws no text of its own: a click acts on the block
    /// and a drag from it selects nothing.
    Block { key: page::Key, head: bool },
    /// The prompt pinned above the history: a click shows it.
    Sticky(page::Key),
}

/// The press the button is down from, and what its click was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Press {
    pub target: Target,
    /// The surface cell it went down on: a second click counts only here.
    pub cell: (usize, usize),
    pub at: u64,
    /// How many clicks this one is, from one. A fourth begins again.
    pub count: u8,
}

/// The selection the button is dragging out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Drag {
    /// Where the selection was anchored: the press, or the word or row the
    /// click count chose. It never moves while the button is down.
    pub anchor: selection::Point,
    /// Where it reaches now.
    pub head: selection::Point,
    /// Whether the pointer left the cell it went down on: what tells a drag
    /// from a click, and a click that folds from a drag that selects.
    pub moved: bool,
    /// The surface column the pointer is at, for the rows a scroll brings.
    pub column: usize,
    /// Which edge of the history it is held past, if any.
    pub edge: Option<Way>,
}

/// The pointer's gesture: what a press armed, what a drag holds, and when the
/// edge it is held past takes its next row.
///
/// A key, a paste, a resize or another session ends it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Pointer {
    /// The last press, kept past its release so a second click on the same
    /// cell and within [`CLICK_MS`] counts as one more.
    pub press: Option<Press>,
    pub drag: Option<Drag>,
    /// When the edge drag takes its next row.
    pub due: Option<u64>,
}

impl Pointer {
    /// How many clicks a press on `cell` at `now_ms` is.
    fn count(&self, cell: (usize, usize), now_ms: u64) -> u8 {
        let Some(press) = self.press else {
            return 1;
        };
        if press.cell != cell || now_ms.saturating_sub(press.at) > CLICK_MS {
            return 1;
        }

        match press.count {
            1 => 2,
            2 => 3,
            _ => 1,
        }
    }

    /// Ends whatever gesture was in progress: a press is not a continuation
    /// of one, and a key is not part of one.
    fn clear(&mut self) {
        *self = Self::default();
    }
}

impl App {
    /// The history row the pointer is on, clamped to the rows the history
    /// shows, and the edge it is held past when it is past one.
    fn edge(&self, row: usize) -> (usize, Option<Way>) {
        let last = self.view.rows.saturating_sub(1);
        if self.view.rows == 0 {
            return (0, None);
        }
        if row < self.top_rows {
            return (0, Some(Way::Back));
        }

        let at = row - self.top_rows;
        if at >= last {
            return (last, Some(Way::On));
        }

        (at, None)
    }

    /// The point of the history's text at a surface cell, and the row it
    /// belongs to.
    fn place_at(
        &self,
        column: usize,
        at: usize,
    ) -> Option<(selection::Point, Arc<source::RowSource>)> {
        let outline = &self.view.outline;
        let hit = outline.hit(column, at)?;
        let half = half(hit.part)?;
        let (row, byte) = outline.screen().get(at)?.line()?.source_at(hit.column)?;
        let point = selection::Point {
            key: hit.key,
            half,
            index: row.index,
            at: byte,
        };

        Some((point, row.clone()))
    }

    /// The point the pointer is over, if it is over text.
    fn point_at(&self, column: usize, at: usize) -> Option<selection::Point> {
        self.place_at(column, at).map(|(point, _)| point)
    }

    /// The button went down at a surface cell.
    pub(super) fn press(
        &mut self,
        column: usize,
        row: usize,
        now_ms: u64,
        intents: &mut Vec<Intent>,
    ) {
        let count = self.pointer.count((column, row), now_ms);
        self.pointer.drag = None;
        self.pointer.due = None;

        // The prompt pinned above the history is one row of it, and a click
        // on it goes there.
        if let Some((sticky_row, key)) = self.sticky_prompt
            && row == sticky_row
        {
            self.pointer.press = Some(Press {
                target: Target::Sticky(key),
                cell: (column, row),
                at: now_ms,
                count,
            });

            return;
        }

        let Some(at) = row
            .checked_sub(self.top_rows)
            .filter(|at| *at < self.view.rows)
        else {
            // Below the history are the draft and the badges above it: those
            // act at once, as they always have.
            self.pointer.press = None;
            if row >= self.editor_top {
                self.view.composer.click(row - self.editor_top, column);
            } else if row + 1 == self.editor_top && column < self.badge {
                // The parent's name goes to the parent; the rest lists them all.
                match self.parent_at(column) {
                    Some(parent) => self.show(&parent),
                    None => self.act(Action::Sessions, intents),
                }
            }

            return;
        };

        // A press arms a selection. Whether it was a click, a double click or
        // a drag is not known until the button comes up.
        let placed = self.place_at(column, at);
        let target = match &placed {
            Some((point, _)) => Target::Text(*point),
            None => match self.view.outline.hit(column, at) {
                Some(hit) => Target::Block {
                    key: hit.key,
                    head: matches!(hit.part, Part::Head(_)),
                },
                // A banner row belongs to no block: there is nothing to arm.
                None => {
                    self.pointer.press = None;

                    return;
                }
            },
        };
        self.pointer.press = Some(Press {
            target,
            cell: (column, row),
            at: now_ms,
            count,
        });

        let Some((point, source)) = placed else {
            return;
        };
        // A second click takes the word under it and a third the row: both
        // are a range of the row's own bytes, so both copy as that text.
        let span = match count {
            1 => point.at..point.at,
            2 => source::word_at(&source.shown, point.at),
            _ => source::row_span(&source.shown),
        };
        let anchor = selection::Point {
            at: span.start,
            ..point
        };
        let head = selection::Point {
            at: span.end,
            ..point
        };
        self.pointer.drag = Some(Drag {
            anchor,
            head,
            moved: false,
            column,
            edge: None,
        });
    }

    /// The button moved to a surface cell while it is down.
    pub(super) fn drag(&mut self, column: usize, row: usize, now_ms: u64) {
        let Some(press) = self.pointer.press else {
            return;
        };
        let (at, edge) = self.edge(row);
        let moved = press.cell != (column, row);
        let point = self.point_at(column, at);

        let Some(drag) = &mut self.pointer.drag else {
            return;
        };
        if moved {
            drag.moved = true;
        }
        drag.column = column;
        if let Some(point) = point {
            drag.head = point;
        }
        drag.edge = edge;
        self.pointer.due = edge.map(|_| now_ms.saturating_add(EDGE_MS));
    }

    /// The button came up: what the gesture turned out to be.
    pub(super) fn release(&mut self, intents: &mut Vec<Intent>) {
        let Some(press) = self.pointer.press else {
            self.pointer.drag = None;
            self.pointer.due = None;

            return;
        };

        let moved = self.pointer.drag.is_some_and(|drag| drag.moved);
        self.pointer.due = None;

        // A drag, or a click that took a word or a row, copies what it took
        // and is gone: what was selected is not left on the screen.
        if moved || press.count > 1 {
            self.copy_selection(intents);
            self.pointer.drag = None;

            return;
        }

        self.pointer.drag = None;
        match press.target {
            Target::Sticky(key) => self.view.outline.show(key),
            Target::Text(point) if point.half == Half::Head => self.click_head(point.key),
            Target::Block { key, head: true } => self.click_head(key),
            Target::Text(_) | Target::Block { head: false, .. } => {}
        }
    }

    /// One click on the head of a block: it folds when it folds, and a block
    /// that cannot fold is what the person is reading from then on.
    fn click_head(&mut self, key: page::Key) {
        if !self.fold(key) {
            self.view.outline.show(key);
        }
    }

    /// Copies what the drag selected, and says how much of it there is.
    fn copy_selection(&mut self, intents: &mut Vec<Intent>) {
        let Some(drag) = self.pointer.drag else {
            return;
        };

        match selection::text(&self.view.outline, drag.anchor, drag.head) {
            Some(selection::Copied::Text(text)) => {
                self.tell(format!(
                    "copied {}",
                    page::count(text.lines().count(), "line")
                ));
                intents.push(Intent::Copy(text));
            }
            Some(selection::Copied::TooLarge(bytes)) => {
                self.tell_problem(format!("too large to copy: {bytes} bytes"));
            }
            None => {}
        }
    }

    /// One more row of the history while a drag is held past its edge, or the
    /// end of the history and nothing more.
    pub(super) fn step_edge(&mut self, now_ms: u64) {
        let Some(drag) = self.pointer.drag else {
            self.pointer.due = None;

            return;
        };
        let Some(way) = drag.edge else {
            self.pointer.due = None;

            return;
        };

        let before = self.view.outline.top();
        self.scroll(1, way);
        if self.view.outline.top() == before {
            // The history ends here: the selection keeps the rows it has and
            // the pointer stops asking for more.
            if let Some(drag) = &mut self.pointer.drag {
                drag.edge = None;
            }
            self.pointer.due = None;

            return;
        }

        // The head rides the edge row it was clamped to, so the selection
        // grows by exactly the row the scroll brought in.
        let at = match way {
            Way::On => self.view.rows.saturating_sub(1),
            Way::Back => 0,
        };
        if let Some(point) = self.point_at(drag.column, at)
            && let Some(drag) = &mut self.pointer.drag
        {
            drag.head = point;
        }
        self.pointer.due = Some(now_ms.saturating_add(EDGE_MS));
    }

    /// Any key, paste, resize or other session ends the pointer's gesture.
    pub(super) fn clear_pointer(&mut self) {
        self.pointer.clear();
    }
}

/// Which half of a block a row of the layout belongs to.
fn half(part: Part) -> Option<Half> {
    match part {
        Part::Head(_) => Some(Half::Head),
        Part::Body(_) => Some(Half::Body),
        Part::Gap => None,
    }
}
