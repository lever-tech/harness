//! The owner's side: its lines, the window they fill, and the reads that
//! keep that window whole.
//!
//! Nothing of the owner's is applied outside a connection this page opened,
//! and nothing of a session that is no longer shown changes what is on
//! screen. A record that does not follow the last one loses the window, and
//! the next head says where reading begins again.

use super::{
    Connection, Coordinator, HISTORY_MOST, Hello, PAGES_MOST, RECORDS_MOST, Reading, WindowBytes,
};
use crate::blocks::name;
use lh_session::{
    protocol::{Down, Event, Glance, Up, Want},
    record::{Record, Seq},
};
use lh_view::page;
use std::sync::Arc;

impl Coordinator {
    /// Takes one line of the owner's.
    pub(super) fn receive(&mut self, down: Down, wire_bytes: usize) -> Vec<u8> {
        self.submitted = false;

        // Nothing of the owner's is applied outside a connection this page
        // opened: the tail of a stream that went is not news.
        if !self.connected {
            return self.encode(Vec::new());
        }

        if self.hello != Hello::Spoken && !matches!(down, Down::Hello { .. }) {
            return self.encode(Vec::new());
        }
        let mut recorded = Vec::new();
        match down {
            Down::Hello { version } => self.on_hello(version),
            Down::Briefs { briefs } => self.on_briefs(briefs),
            Down::Gone { sessions } => self.on_gone(sessions, "was put away"),
            Down::Deleted { sessions } => self.on_gone(sessions, "was deleted"),
            Down::Created { tag, session } => self.on_created(tag, session),
            Down::Profiles { tag, profiles } => {
                if self.profiles_tag == Some(tag) {
                    self.profiles_tag = None;
                    self.profiles = profiles;
                }
            }
            Down::Done { tag } => self.on_replied(tag, None),
            Down::Failed { tag, error } => self.on_replied(tag, Some(error)),
            Down::Event { session, event } => {
                recorded = self.on_event(session, event, wire_bytes);
            }
            Down::Page {
                tag,
                session,
                from,
                records,
            } => self.on_page(tag, session, from, records, wire_bytes),
            // Recall and Loadable are a later milestone's: nothing asks for
            // them yet, and nothing of them is kept.
            _ => {}
        }
        self.flow();
        self.encode(recorded)
    }

    /// Takes what happened in a session. A prompt of this page's is settled
    /// by the session that holds it, shown or not; nothing else of a session
    /// that is no longer shown changes what is on screen.
    fn on_event(
        &mut self,
        session: String,
        event: Event,
        wire_bytes: usize,
    ) -> Vec<(String, String)> {
        if self.selected.as_deref() != Some(session.as_str()) {
            return Vec::new();
        }

        if !self.head && !matches!(&event, Event::Head { .. }) {
            return Vec::new();
        }
        match &event {
            Event::Head {
                next,
                glance,
                catchup,
                ..
            } => self.begin_head(&session, *next, glance, catchup, wire_bytes),
            Event::Record { seq, record } => {
                if *seq != self.mirror.history().next() {
                    self.mirror.lose();
                    self.head = false;
                    self.reading = None;
                    self.dwell.forget();
                    self.answered = None;
                    return Vec::new();
                }
                self.window_bytes.add(*seq, wire_bytes);
                if let Record::Input(input) = &**record {
                    self.took(input, &session);
                }
            }
            _ => {}
        }

        let recorded = page::recorded(&self.mirror, &event);
        self.mirror.apply(event);
        self.trim();

        if self.mirror.question.is_none() {
            self.answered = None;
        }

        recorded
            .into_iter()
            .map(|(from, to)| (name(&from), name(&to)))
            .collect()
    }

    /// The subscription of the session shown begins: nothing was missed from
    /// here on, and a prompt still in the air is where the queue says.
    fn begin_head(
        &mut self,
        session: &str,
        next: Seq,
        glance: &Glance,
        catchup: &[Arc<Record>],
        wire_bytes: usize,
    ) {
        let joins = self
            .mirror
            .history()
            .next()
            .checked_add(catchup.len() as Seq)
            == Some(next);
        if joins {
            if !catchup.is_empty() {
                self.window_bytes.add(next - 1, wire_bytes);
                for record in catchup {
                    if let Record::Input(input) = &**record {
                        self.took(input, session);
                    }
                }
            }
        } else {
            self.window_bytes = WindowBytes::default();
            self.visible_end = None;
        }
        self.subscribing = false;
        self.head = true;
        self.head_next = next;
        self.pages = 0;
        self.further = false;
        self.reading = None;
        self.capped = false;
        self.oversize_at = None;

        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if Some(pending.session.as_str()) != self.selected.as_deref() {
            return;
        }
        let key = pending.key;
        let at = pending.at;
        let queued = glance
            .queue
            .iter()
            .any(|input| input.key == key && Some(input.client.as_str()) == self.client.as_deref());

        if queued {
            self.pending = None;
            return;
        }
        if let Some(pending) = self.pending.as_mut() {
            // Records were written past where it was sent from: whether the
            // session took it is not in what this window shows. Before that,
            // its own line is still to come.
            pending.uncertain = next > at;
        }
    }

    /// Takes the records asked for with `tag`, where they are still the ones
    /// the page is waiting for: a page for a session that is no longer shown
    /// changes nothing.
    fn on_page(
        &mut self,
        tag: u64,
        session: String,
        from: Seq,
        records: Vec<Arc<Record>>,
        wire_bytes: usize,
    ) {
        let Some(reading) = self.reading.take_if(|reading| reading.tag == tag) else {
            return;
        };
        if reading.session != session || self.selected.as_deref() != Some(session.as_str()) {
            return;
        }
        let first = self.mirror.history().first();
        if reading.before != first
            || records.is_empty()
            || records.len() > reading.limit
            || from.checked_add(records.len() as Seq) != Some(first)
        {
            self.capped = true;
            self.notice = Some("an earlier page did not join the history".into());
            return;
        }
        for record in &records {
            if let Record::Input(input) = &**record {
                self.took(input, &session);
            }
        }
        if self.window_bytes.total.saturating_add(wire_bytes) > HISTORY_MOST {
            // The page can still settle a receipt, but cannot grow the window.
            self.capped = true;
            self.oversize_at = Some(first);
            self.notice = Some("earlier history is larger than this window".into());
            return;
        }
        self.window_bytes.add(first - 1, wire_bytes);
        self.mirror.page(from, records);
        self.trim();
    }

    /// Asks the owner for what the window lacks: its head, or records before
    /// it, one request at a time.
    pub(super) fn flow(&mut self) {
        if self.connection != Connection::Online {
            return;
        }
        let Some(session) = self.selected.clone() else {
            return;
        };
        if !self.head {
            if !self.subscribing {
                let after = match self.mirror.want(false) {
                    Some(Want::Subscribe { after }) => after,
                    _ => None,
                };
                self.subscribing = true;
                self.send(Up::Subscribe { session, after });
            }
            return;
        }
        self.replay();
        if self.reading.is_some() {
            return;
        }

        let reconcile = self.pending.as_ref().is_some_and(|pending| {
            pending.session == session && self.mirror.history().first() > pending.at
        });
        let more = std::mem::take(&mut self.further);
        if self.capped && !more {
            return;
        }

        match self.mirror.want(more || reconcile) {
            Some(Want::Subscribe { after }) => {
                if !self.subscribing {
                    self.subscribing = true;
                    self.send(Up::Subscribe { session, after });
                }
            }
            Some(Want::Read { before, limit }) => self.read(session, before, limit, more),
            None => {}
        }
    }

    fn read(&mut self, session: String, before: Seq, limit: usize, more: bool) {
        let room = RECORDS_MOST.saturating_sub(self.held());
        let limit = limit.min(room);

        if self.pages >= PAGES_MOST || limit == 0 {
            self.capped = true;
            if more {
                self.notice = Some("earlier records are more than this window holds".into());
            }
            return;
        }

        self.pages = self.pages.saturating_add(1);
        self.tag = self.tag.saturating_add(1);
        let tag = self.tag;
        self.reading = Some(Reading {
            tag,
            session: session.clone(),
            before,
            limit,
        });
        self.send(Up::Read {
            tag,
            session,
            before,
            limit,
        });
    }

    /// Keeps the window in its bound. A prefix goes, and nothing is read back
    /// unasked for in this window: a record read again would go again.
    fn trim(&mut self) {
        let history = self.mirror.history();
        let (first, next) = (history.first(), history.next());

        let keep = first.max(next.saturating_sub(RECORDS_MOST as u64));
        let keep = self.window_bytes.fit(keep, HISTORY_MOST);
        if keep > first {
            self.mirror.trim_before(keep);
            self.trimmed = true;
            self.capped = true;
        }
    }
}
