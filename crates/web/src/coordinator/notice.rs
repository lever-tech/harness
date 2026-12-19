//! What the status slot says for a moment: how it reads, how long it stands,
//! and the ones before it kept to be read again.
//!
//! A notice is said with a severity, so that what did not happen reads as the
//! theme's fault and what did as the muted line it always was. It stands for
//! [`NOTICE_MS`] and no longer: the page is told how long that is, in the only
//! clock there is between the two, and paints the slot's next word — the
//! connection, or nothing — once it is up. The log keeps when each was said, in
//! the terminal's own clock word, so a row of it reads as a row of the
//! terminal's help does.
use super::Coordinator;
use crate::state::NoticeOut;
use lh_core::time::Wall;
use std::collections::VecDeque;

/// How long a notice stands in the status slot.
pub(super) const NOTICE_MS: u64 = 3_000;

/// How many notices are kept to be read again.
pub(super) const LOG: usize = 20;

/// The characters a notice keeps: the terminal's own bound on a row it places
/// no width of its own, which is what a notice is on both surfaces. The names
/// in these words are a page's, so a name it chooses is not what leaves an
/// answer no page can be told whole.
const TEXT_MOST: usize = 200;

/// Whether a notice says what happened, or that it did not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Severity {
    /// Something happened.
    Info,
    /// Something did not: it reads in the theme's fault.
    Problem,
}

impl Severity {
    /// How a page reads this severity: the word the state carries.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Problem => "problem",
        }
    }
}

/// One thing the person was told, and its number.
#[derive(Clone, Debug)]
pub(super) struct Notice {
    pub(super) text: String,
    pub(super) severity: Severity,
    /// The number of the saying, counting from one. The same words said again
    /// are another saying: a page times the one it is showing, and starts
    /// again when this changes.
    id: u64,
    /// When it was said, as far as this client has been told, where it has
    /// been told at all.
    at_unix_ms: Option<Wall>,
}

impl Notice {
    /// This notice as the page reads it: it is the one standing, and the time
    /// it stands for ends it. `utc_offset_seconds` is the page's own, given by
    /// it, and the clock word is read through it.
    pub(super) fn said(&self, utc_offset_seconds: i32) -> NoticeOut {
        NoticeOut {
            text: self.text.clone(),
            severity: self.severity.name(),
            id: self.id,
            at: self.at(utc_offset_seconds),
            in_ms: Some(NOTICE_MS),
        }
    }

    /// This notice as the log keeps it, with no time of its own to stand.
    pub(super) fn kept(&self, utc_offset_seconds: i32) -> NoticeOut {
        NoticeOut {
            text: self.text.clone(),
            severity: self.severity.name(),
            id: self.id,
            at: self.at(utc_offset_seconds),
            in_ms: None,
        }
    }

    /// When it was said, on the wall: `hh:mm:ss`, as the terminal's help reads
    /// the second of a notice, and nothing where no clock has said.
    fn at(&self, utc_offset_seconds: i32) -> String {
        let Some(at) = self.at_unix_ms else {
            return String::new();
        };
        let day = i128::from(at.millis() / 1000) + i128::from(utc_offset_seconds);
        let day = day.rem_euclid(86_400);
        let (hour, minute, second) = (day / 3600, day % 3600 / 60, day % 60);

        format!("{hour:02}:{minute:02}:{second:02}")
    }
}

/// The notices said, the oldest first, the newest last: bounded to [`LOG`],
/// where the oldest gives way.
#[derive(Default)]
pub(super) struct Log {
    said: VecDeque<Notice>,
    number: u64,
}

impl Log {
    /// Numbers `text` as the next saying, keeps it, and answers it: the words
    /// are what the person would read, cut where they are longer than
    /// [`TEXT_MOST`] and marked so, and `at_unix_ms` is when they were said.
    fn say(&mut self, severity: Severity, text: String, at_unix_ms: Option<Wall>) -> Notice {
        self.number = self.number.saturating_add(1);

        let notice = Notice {
            text: trimmed(text),
            severity,
            id: self.number,
            at_unix_ms,
        };

        if self.said.len() == LOG {
            self.said.pop_front();
        }
        self.said.push_back(notice.clone());

        notice
    }

    /// Every notice kept, the oldest first.
    pub(super) fn all(&self) -> impl DoubleEndedIterator<Item = &Notice> + ExactSizeIterator {
        self.said.iter()
    }
}

/// `text` as the log keeps it: [`TEXT_MOST`] characters of it, ending in a mark
/// where that cuts it.
pub(super) fn trimmed(text: String) -> String {
    if text.chars().count() <= TEXT_MOST {
        return text;
    }

    let kept: String = text.chars().take(TEXT_MOST - 1).collect();

    format!("{kept}…")
}

impl Coordinator {
    /// Says one thing in the status slot, and keeps it in the log.
    pub(super) fn tell_as(&mut self, severity: Severity, text: String) {
        self.notice = Some(self.notices.say(severity, text, self.wall_ms));
        self.notices_dirty = true;
    }

    /// Tells the person what happened.
    pub(super) fn tell(&mut self, text: impl Into<String>) {
        self.tell_as(Severity::Info, text.into());
    }

    /// Tells the person what did not happen: it reads as a problem.
    pub(super) fn tell_problem(&mut self, text: impl Into<String>) {
        self.tell_as(Severity::Problem, text.into());
    }

    /// The notice standing, as a page reads it: nothing where none is.
    pub(super) fn notice_out(&self) -> Option<NoticeOut> {
        self.notice
            .as_ref()
            .map(|notice| notice.said(self.utc_offset_seconds))
    }

    /// The notices kept, the oldest first, as a page reads them.
    pub(super) fn log_out(&self) -> Vec<NoticeOut> {
        self.notices
            .all()
            .map(|notice| notice.kept(self.utc_offset_seconds))
            .collect()
    }
}
