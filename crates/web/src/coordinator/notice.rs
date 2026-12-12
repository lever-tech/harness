//! What the status slot says for a moment: how it reads, how long it stands,
//! and the ones before it kept to be read again.
//!
//! A notice is said with a severity, so that what did not happen reads as the
//! theme's fault and what did as the muted line it always was. It stands for
//! [`NOTICE_MS`] and no longer: the page is told how long that is, in the only
//! clock there is between the two, and paints the slot's next word — the
//! connection, or nothing — once it is up.
use super::Coordinator;
use crate::state::NoticeOut;
use std::collections::VecDeque;

/// How long a notice stands in the status slot.
pub(super) const NOTICE_MS: u64 = 3_000;

/// How many notices are kept to be read again.
pub(super) const LOG: usize = 20;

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
}

impl Notice {
    /// This notice as the page reads it: it is the one standing, and the time
    /// it stands for ends it.
    pub(super) fn said(&self) -> NoticeOut {
        NoticeOut {
            text: self.text.clone(),
            severity: self.severity.name(),
            id: self.id,
            in_ms: Some(NOTICE_MS),
        }
    }

    /// This notice as the log keeps it, with no time of its own.
    pub(super) fn kept(&self) -> NoticeOut {
        NoticeOut {
            text: self.text.clone(),
            severity: self.severity.name(),
            id: self.id,
            in_ms: None,
        }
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
    /// Numbers `text` as the next saying, keeps it, and answers it.
    fn say(&mut self, severity: Severity, text: String) -> Notice {
        self.number = self.number.saturating_add(1);

        let notice = Notice {
            text,
            severity,
            id: self.number,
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

impl Coordinator {
    /// Says one thing in the status slot, and keeps it in the log.
    pub(super) fn tell_as(&mut self, severity: Severity, text: String) {
        self.notice = Some(self.notices.say(severity, text));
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
        self.notice.as_ref().map(Notice::said)
    }

    /// The notices kept, the oldest first, as a page reads them.
    pub(super) fn log_out(&self) -> Vec<NoticeOut> {
        self.notices.all().map(Notice::kept).collect()
    }
}
