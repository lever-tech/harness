//! A request read whole: which question it reads, and how far in it is.
//!
//! What a request says is the owner's, in the mirror or approval queue:
//! nothing of that is copied here, so nothing here can go stale but the
//! place in the text. The whole of it is reachable: a page of paging is
//! the rows that show, and the marks say how much stands beyond them.
use super::App;
use lh_front::{Line, line::Style};

pub(super) struct Review {
    /// The session on screen when the review was opened, and the asking
    /// session and call it reads: switching views or advancing to another
    /// approval ends this review.
    viewed: String,
    session: String,
    call: String,
    /// The first row of the request shown, and how many of its rows fit
    /// under the marks: a page of paging is that count.
    top: usize,
    rows: usize,
}

impl Review {
    pub(super) fn new(viewed: &str, session: &str, call: &str) -> Self {
        Self {
            viewed: viewed.into(),
            session: session.into(),
            call: call.into(),
            top: 0,
            rows: 0,
        }
    }

    /// Whether it reads the question that still waits in the session shown,
    /// whether or not a menu stands over it.
    pub(super) fn stands(&self, viewed: &str, waiting: Option<(&str, &str)>) -> bool {
        self.viewed == viewed && waiting == Some((self.session.as_str(), self.call.as_str()))
    }

    /// The rows of the request that show in `room` rows, with a mark for
    /// what stands beyond them either way.
    pub(super) fn region(&mut self, lines: Vec<Line>, room: usize) -> Vec<Line> {
        if room == 0 || lines.is_empty() {
            self.rows = 0;

            return Vec::new();
        }

        // Never past the last full page, and never scrolled when everything fits.
        let max_top = if lines.len() <= room {
            0
        } else {
            lines.len().saturating_sub(room.saturating_sub(1).max(1))
        };
        self.top = self.top.min(max_top);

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

    /// Scrolls the request by `lines` (negative up, positive down). What is
    /// past either end is the next screen's to settle.
    pub(super) fn scroll(&mut self, lines: isize) {
        self.top = self.top.saturating_add_signed(lines);
    }

    /// How many content rows fit in the review region on the last screen.
    pub(super) fn rows(&self) -> usize {
        self.rows.max(1)
    }
}

impl App {
    /// Reads the whole of the request a waiting question asks about, or closes
    /// the review when it is already shown. Gives the question its keys: one
    /// that was put off is come back to by reading it. Nothing here answers
    /// anything: reading is no consent, and closing is none either.
    pub(super) fn open_review(&mut self) {
        if self.queued().is_empty() {
            return self.tell("no approval waits".into());
        }

        let standing = self
            .review
            .as_ref()
            .is_some_and(|review| review.stands(&self.view.session, self.waiting_target()));

        if self.menus.is_empty() && standing {
            self.review = None;
            return;
        }

        // A menu is a thing being typed in: a request is read where the
        // question's keys are, not under it.
        self.menus.clear();
        if self.waiting_target().is_none() {
            self.view.deferred.clear();
        }
        if !standing
            && let Some((session, call)) = self
                .waiting_target()
                .map(|(session, call)| (session.to_owned(), call.to_owned()))
        {
            self.review = Some(Review::new(&self.view.session, &session, &call));
        }
    }

    /// Scrolls the request being read by `lines`, where one is read. The
    /// keys are the question's here: its answers stay its own.
    pub(super) fn scroll_review(&mut self, lines: isize) {
        if let Some(review) = self.review.as_mut() {
            review.scroll(lines);
        }
    }
}
