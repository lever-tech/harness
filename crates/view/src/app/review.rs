//! A request read whole: which question it reads, and how far in it is.
//!
//! What a request says is the owner's, in the mirror: the call is its
//! record, and what it would be given is the question's. Nothing of that is
//! copied here, so nothing here can go stale but the place in the text. The
//! whole of it is reachable: a page of paging is the rows that show, and the
//! marks say how much stands beyond them.
use super::App;
use crate::{command::Way, page::lines::live::Live};
use lh_front::{Line, line::Style};
use lh_session::protocol::Mirror;

pub(super) struct Review {
    /// The session it was opened in, and the call it reads: another
    /// question, or another session, is another request.
    pub(super) session: String,
    pub(super) call: String,
    /// The first row of the request shown, and how many of its rows fit
    /// under the marks: a page of paging is that count.
    top: usize,
    rows: usize,
}

impl Review {
    pub(super) fn new(session: &str, call: &str) -> Self {
        Self {
            session: session.into(),
            call: call.into(),
            top: 0,
            rows: 0,
        }
    }

    /// Whether it reads the question that still waits in the session shown,
    /// whether or not a menu stands over it.
    pub(super) fn stands(&self, session: &str, waiting: Option<&str>) -> bool {
        self.session == session && waiting == Some(self.call.as_str())
    }

    /// The rows of the request that show in `room` rows, with a mark for
    /// what stands beyond them either way.
    pub(super) fn region(&mut self, mirror: &Mirror, width: usize, room: usize) -> Vec<Line> {
        let lines = Live::review(mirror, width);
        if room == 0 || lines.is_empty() {
            self.rows = 0;

            return Vec::new();
        }

        // Never past its end, and never at a row that is gone.
        self.top = self.top.min(lines.len().saturating_sub(1));

        // A mark takes a row of its own, and only where there is one to
        // spare: a region of one row says nothing of what is beyond it.
        let mut content = room;
        let above = self.top > 0 && content > 1;

        if above {
            content -= 1;
        }

        let below = lines.len() > self.top + content && content > 1;

        if below {
            content -= 1;
        }

        let mut shown: Vec<Line> = lines.iter().skip(self.top).take(content).cloned().collect();

        if below {
            let rest = lines.len() - self.top - shown.len();

            shown.push(Line::new(Style::Muted, &format!("… +{rest}")));
        }
        if above {
            shown.insert(0, Line::new(Style::Muted, &format!("↑ {}", self.top)));
        }

        self.rows = content.max(1);

        shown
    }

    /// A page of the request on, or back. What is past either end is the
    /// next screen's to settle.
    pub(super) fn page(&mut self, way: Way) {
        let step = self.rows.max(1);

        self.top = match way {
            Way::On => self.top.saturating_add(step),
            Way::Back => self.top.saturating_sub(step),
        };
    }
}

impl App {
    /// Reads the whole of the request a waiting question asks about, and
    /// gives the question its keys: one that was put off is come back to by
    /// reading it, and one being read is read from its first rows again.
    /// Nothing here answers anything: reading is no consent, and closing is
    /// none either.
    pub(super) fn open_review(&mut self) {
        let Some(call) = self.view.question().map(str::to_owned) else {
            return self.tell("no approval waits".into());
        };

        // A menu is a thing being typed in: a request is read where the
        // question's keys are, not under it.
        self.menus.clear();
        self.view.deferred = None;
        self.review = Some(Review::new(&self.view.session, &call));
    }

    /// A page of the request being read on or back, where one is read. The
    /// keys are the question's here: its answers stay its own.
    pub(super) fn page_review(&mut self, way: Way) {
        if let Some(review) = self.review.as_mut() {
            review.page(way);
        }
    }
}
