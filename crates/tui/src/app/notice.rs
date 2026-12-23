//! What the draft's status slot says: the last thing said, for a moment,
//! and the ones before it kept to be read again.
use lh_core::time::Wall;
use lh_front::{Line, line::Style, width::columns};
use lh_view::ask::Severity;
use std::collections::VecDeque;

/// How long a notice stands in the status slot.
pub(super) const NOTICE_MS: u64 = 3_000;

/// How many notices are kept to be read again.
pub(super) const LOG: usize = 20;

/// How a severity reads in the status slot.
pub(super) trait Reads {
    /// This severity's role in the theme.
    fn style(self) -> Style;

    /// `text` as the status slot holds it, `room` columns wide, ending in a
    /// mark where that cuts it: the whole of it is in the log.
    ///
    /// One of the slot's columns is the space that keeps the rule filling the
    /// border off its first word, as every other piece of the row keeps one,
    /// and nothing is said where that leaves no room for a word.
    fn line(self, text: &str, room: usize) -> Line;
}

impl Reads for Severity {
    fn style(self) -> Style {
        match self {
            Self::Info => Style::Notice,
            Self::Problem => Style::Fault,
        }
    }

    fn line(self, text: &str, room: usize) -> Line {
        let Some(room) = room.checked_sub(1) else {
            return Line::default();
        };
        let style = self.style();
        let line = Line::new(style, text);
        let said = match (columns(text) <= room, room) {
            (true, _) => line,
            (false, 0) => return Line::default(),
            (false, room) => line.clip(room - 1).and(style, "…".into()),
        };
        let mut space = Line::new(style, " ");
        space.spans.extend(said.spans);

        space
    }
}

/// One thing the person was told, and when.
#[derive(Clone, Debug)]
pub(super) struct Notice {
    pub(super) text: String,
    pub(super) severity: Severity,
    /// When it was said, on this client's clock.
    pub(super) at_unix_ms: Wall,
}

/// The notices said, the oldest first, the newest last: bounded to `LOG`,
/// where the oldest gives way.
#[derive(Default)]
pub(super) struct Log(VecDeque<Notice>);

impl Log {
    /// Keeps `notice`, forgetting the oldest where that is one more than
    /// `LOG`.
    pub(super) fn push(&mut self, notice: Notice) {
        if self.0.len() == LOG {
            self.0.pop_front();
        }
        self.0.push_back(notice);
    }

    /// Every notice kept, the oldest first.
    pub(super) fn all(&self) -> impl DoubleEndedIterator<Item = &Notice> + ExactSizeIterator {
        self.0.iter()
    }
}
