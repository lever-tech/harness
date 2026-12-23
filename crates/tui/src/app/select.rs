//! What a press on the screen begins: a click, or a drag that selects.
//!
//! A press arms; nothing happens until the button comes up. A release where
//! it went down, with the pointer never moved off that cell and the press its
//! first click, is a click: a click on the head of a block that folds folds
//! it — once, because the press folded nothing of its own — and a click on the
//! draft's badge goes where the badge says. Any other release copies what the
//! drag crossed, badge or not, which is why the fold waits: a drag that begins
//! on a head row selects from it instead.
//!
//! A selection is anchored to text, never to the screen (see [`selection`]),
//! so a streamed delta, a rewrap or an auto-scrolled page under the pointer
//! never moves what the person is holding. The history, the question's rows
//! under it, the draft's border and the draft are one screen and one
//! selection: a drag that begins in the history and ends in the draft takes
//! both, in the order they are read.
use super::{App, Intent};
use crate::{
    selection,
    selection::{Band, Half},
};
use lh_front::{Line, source};
use lh_view::{
    command::{Action, Way},
    outline::Part,
    page,
};
use std::sync::Arc;

/// How long after a press a second one on the same cell makes a double click,
/// and a third a triple. The clock is the one `handle` is given.
pub(super) const CLICK_MS: u64 = 400;

/// How often a drag held past the edge of the history takes one more row.
pub(super) const EDGE_MS: u64 = 60;

/// The control a press on the border's badge is, named by the row it opens.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Badge {
    Parent(String),
    Sessions,
}

/// What pressing a cell asks for.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Target {
    /// A row of the history's text: the selection begins here.
    Text(selection::Point),
    /// A block row that draws no text of its own: a click acts on the block
    /// and a drag from it selects nothing.
    Block { key: page::Key, head: bool },
    /// The border's name at its right end: a click goes to the named row, or
    /// lists the sessions where it names none. Which control it is is read where the
    /// press lands, so a border that redraws under the button still acts on
    /// the badge that was pressed.
    Badge { of: Badge },
    /// The way back to the end of the history, which floats over its last row.
    Latest,
    /// A row a click does nothing on: a fact under the history, the draft's
    /// own rows, the border past its badge.
    Nothing,
}

/// The press the button is down from, and what its click was.
#[derive(Clone, Debug, PartialEq)]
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
#[derive(Clone, Debug, Default, PartialEq)]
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
        let Some(press) = &self.press else {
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
        if row >= last {
            return (last, Some(Way::On));
        }

        (row, None)
    }

    /// The control a press at `column` of `row` is: where the border names
    /// the session, the parent's name opens that session and the rest of the
    /// name lists the sessions. A cell of a row with no word is no control,
    /// and neither is a name the border has cut.
    fn badge_at(&self, column: usize, row: usize) -> Option<Badge> {
        let words = self.identity_words()?;
        let on_border = row + 1 == self.editor_top;

        if !on_border || !words.contains(&column) || self.place_at(column, row).is_none() {
            return None;
        }

        Some(match self.parent_at(column) {
            Some(parent) => Badge::Parent(parent),
            None => Badge::Sessions,
        })
    }

    /// The point of text at a surface cell, and the source it names.
    ///
    /// A row under the history names its own text — the question, the fault
    /// the border says, the border's own row, a line of the draft — and a
    /// history row the block and the half of it that row belongs to.
    fn place_at(
        &self,
        column: usize,
        row: usize,
    ) -> Option<(selection::Point, Arc<source::RowSource>)> {
        if row >= usize::from(self.height) {
            return None;
        }
        if row >= self.below_top {
            let (band, line) = self.below.get(row - self.below_top)?;

            return named(line, band, column);
        }

        let at = row;
        let outline = &self.view.outline;
        let hit = outline.hit(column, at)?;
        let half = half(hit.part)?;
        let (source, byte) = outline.screen().get(at)?.line()?.source_at(hit.column)?;
        let point = selection::Point {
            band: Band::History { key: hit.key, half },
            index: source.index,
            at: byte,
        };

        Some((point, source.clone()))
    }

    /// The point the pointer is over, if it is over text.
    fn point_at(&self, column: usize, row: usize) -> Option<selection::Point> {
        self.place_at(column, row).map(|(point, _)| point)
    }

    /// The button went down at a surface cell.
    pub(super) fn press(&mut self, column: usize, row: usize, now_ms: u64) {
        let count = self.pointer.count((column, row), now_ms);
        self.pointer.drag = None;
        self.pointer.due = None;

        // What floats over the last row takes the press, not the text it covers.
        if self.on_latest(column, row) {
            self.pointer.press = Some(Press {
                target: Target::Latest,
                cell: (column, row),
                at: now_ms,
                count,
            });

            return;
        }

        // A press on a history row arms a selection. Whether it was a click,
        // a double click or a drag is not known until the button comes up.
        if row < self.view.rows {
            let placed = self.place_at(column, row);
            let target = match &placed {
                Some((point, _)) => Target::Text(*point),
                None => match self.view.outline.hit(column, row) {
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
            self.arm(column, row, count);

            return;
        }

        // Below the history are the draft's border and the draft itself: the
        // caret goes where the press is, and the press still arms the text a
        // drag would take, so a drag from the draft selects instead of
        // leaving it.
        if row >= self.below_top {
            // The badge is a control only where the border names something
            // to press: a cell of a row with no word of its own is no
            // control, so a drag across it goes where it was going and opens
            // no menu.
            let target = match self.badge_at(column, row) {
                Some(of) => Target::Badge { of },
                None => Target::Nothing,
            };
            self.pointer.press = Some(Press {
                target,
                cell: (column, row),
                at: now_ms,
                count,
            });
            if row >= self.editor_top {
                self.view.composer.click(row - self.editor_top, column);
            }
            self.arm(column, row, count);
        }
    }

    /// Whether a surface cell is the way back to the end of the history.
    pub(super) fn on_latest(&self, column: usize, row: usize) -> bool {
        let button = self.latest.as_ref();

        row + 1 == self.view.rows && button.is_some_and(|button| button.contains(&column))
    }

    /// Whether a surface row is one of the question's: the rows a fact stands
    /// on over the draft, which are text to select while it waits.
    pub(super) fn on_panel(&self, row: usize) -> bool {
        row >= self.below_top && row < self.below_top + self.below.panel.len()
    }

    /// Arms the drag a press begins, from the text under it.
    fn arm(&mut self, column: usize, row: usize, count: u8) {
        let Some((point, source)) = self.place_at(column, row) else {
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
        let Some(cell) = self.pointer.press.as_ref().map(|press| press.cell) else {
            return;
        };
        if self.pointer.drag.is_none() {
            return;
        }

        // A drag that began below the history keeps its head there: over the
        // empty rows of a draft it takes nothing, and never reaches back into
        // the history to scroll it under the person's hand.
        let below = cell.1 >= self.below_top;

        // The head is the text under the pointer. A row that draws nothing of
        // its own — a blank line of the draft — leaves the head where it is,
        // unless the pointer is at the screen's last row: held past the end of
        // the screen it takes one more row of the history, as it always has.
        let (at, edge) = self.edge(row);
        let last = row + 1 == usize::from(self.height);
        let (point, edge) = match self.point_at(column, row) {
            Some(point) if row < self.below_top => (Some(point), edge),
            Some(point) => (Some(point), None),
            None if last && !below => {
                let point = match at < self.view.rows {
                    true => self.point_at(column, at),
                    false => None,
                };

                (point, edge)
            }
            None => (None, None),
        };

        let moved = cell != (column, row);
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

    /// The button came up at a surface cell: what the gesture turned out to be.
    pub(super) fn release(&mut self, intents: &mut Vec<Intent>) {
        let Some(press) = self.pointer.press.clone() else {
            self.pointer.drag = None;
            self.pointer.due = None;

            return;
        };

        let moved = self.pointer.drag.is_some_and(|drag| drag.moved);
        self.pointer.due = None;

        // A press on the border's badge is its click only if the pointer never
        // moved and the press is a single click. The control was resolved
        // where the button went down, so a border redrawn under it still opens
        // the row the badge named. Any movement, even back inside the badge,
        // and a double or triple click, select and copy instead.
        if let Target::Badge { of: badge } = &press.target
            && !moved
            && press.count == 1
        {
            self.pointer.drag = None;
            match badge {
                Badge::Parent(parent) => self.show(parent),
                Badge::Sessions => self.act(Action::Sessions, intents),
            }

            return;
        }

        // Twice on the same cell is still the way to the end, and never a word.
        if press.target == Target::Latest {
            self.view.outline.follow();

            return;
        }

        // A drag, or a click that took a word or a row, copies what it took
        // and is gone: what was selected is not left on the screen.
        if moved || press.count > 1 {
            self.copy_selection(intents);
            self.pointer.drag = None;

            return;
        }

        self.pointer.drag = None;
        match press.target {
            Target::Badge { .. } | Target::Latest => (),
            Target::Text(point) => {
                if let Band::History {
                    key,
                    half: Half::Head,
                } = point.band
                {
                    self.click_head(key);
                }
            }
            Target::Block { key, head: true } => self.click_head(key),
            Target::Block { head: false, .. } | Target::Nothing => {}
        }
    }

    /// One click on the head of a block: it folds when it folds, and is what
    /// the person is reading from then on. The view never scrolls to it.
    fn click_head(&mut self, key: page::Key) {
        self.fold(key);
        self.view.outline.choose(key);
    }

    /// Copies what the drag selected, and says how much of it there is.
    fn copy_selection(&mut self, intents: &mut Vec<Intent>) {
        let Some(drag) = self.pointer.drag else {
            return;
        };
        let copied = selection::text(&self.frame(), drag.anchor, drag.head);

        match copied {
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

/// The point at `column` of one screen row of `band`, and the source it names.
///
/// A row that draws no text has none to take from it, and names none: a draft
/// line with nothing in it is a place the caret goes, not a place a copy
/// begins or ends.
fn named(
    line: &Line,
    band: Band,
    column: usize,
) -> Option<(selection::Point, Arc<source::RowSource>)> {
    if !line.spans.iter().any(|span| !span.text.is_empty()) {
        return None;
    }
    let (source, at) = line.source_at(column)?;
    let point = selection::Point {
        band,
        index: source.index,
        at,
    };

    Some((point, source.clone()))
}

/// Which half of a block a row of the layout belongs to.
fn half(part: Part) -> Option<Half> {
    match part {
        Part::Head(_) => Some(Half::Head),
        Part::Body(_) => Some(Half::Body),
        Part::Gap => None,
    }
}
