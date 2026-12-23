//! A session as one client holds it: a window of the log that ends at its
//! head, what the window means, and what this client asked of the owner.
//!
//! Pure values with zero I/O: bounded [`WindowBytes`] accounting, one
//! subscription or backward read in flight, gap detection, approval
//! deduplication, the [`Pending`] prompt, and [`Dwell`] → [`Up::Seen`].

use crate::{
    dwell::Dwell,
    history::History,
    protocol::{
        Attached, Event, Glance, Live, PAGE_RECORDS, Question, Runtime, Stream, Up, WireError,
    },
    record::{Record, Seq},
};
use lh_core::status::{Phase, Status};
use serde::Serialize;
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    sync::Arc,
};

/// Encoded bytes a window keeps unless its client bounds it tighter.
const WINDOW_BYTES: usize = 128 * 1024 * 1024;

/// Encoded live records and pages, charged through the last record of each
/// batch. A partially retained page still carries its whole charge until its
/// last record leaves the window.
#[derive(Debug, Default)]
struct WindowBytes {
    batches: BTreeMap<Seq, usize>,
    total: usize,
}

impl WindowBytes {
    /// Charges `bytes` to the batch ending at record `through`.
    fn add(&mut self, through: Seq, bytes: usize) {
        let previous = self.batches.insert(through, bytes).unwrap_or(0);
        self.total = self.total.saturating_sub(previous).saturating_add(bytes);
    }

    /// Drops batches ending before `first`, then advances `first` until the
    /// rest fit within `limit`.
    fn fit(&mut self, mut first: Seq, limit: usize) -> Seq {
        while let Some((&through, &bytes)) = self.batches.first_key_value()
            && (through < first || self.total > limit)
        {
            self.batches.pop_first();
            self.total = self.total.saturating_sub(bytes);
            first = first.max(through.saturating_add(1));
        }
        first
    }
}

/// Zero-allocation encoded JSON byte counter, for a client without the raw
/// wire bytes on hand.
pub fn encoded_bytes<T: Serialize + ?Sized>(value: &T) -> usize {
    struct Counter(usize);

    impl io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut counter = Counter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// A prompt this client sent that nothing has settled yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub tag: u64,
    key: u64,
    pub text: String,
    load: Vec<String>,
    /// Files uploaded before it, by digest: what the prompt names, kept so
    /// a retry or a replay sends it whole.
    pub files: Vec<Attached>,
    /// Where the window ended when it was sent: what a reconciliation reads
    /// back to after a reconnect.
    at: Seq,
    /// Nothing has established whether the session took it.
    pub uncertain: bool,
    /// The connection generation its line last went out on: one replay per
    /// connection.
    sent_in: u64,
}

impl Pending {
    fn prompt(&self, session: &str) -> Up {
        Up::Prompt {
            tag: self.tag,
            session: session.to_owned(),
            key: self.key,
            text: self.text.clone(),
            load: self.load.clone(),
            files: self.files.clone(),
        }
    }
}

/// An in-flight backward page read.
#[derive(Clone, Copy, Debug)]
struct Reading {
    tag: u64,
    before: Seq,
    limit: usize,
}

/// Where a mirror is with its session's events.
#[derive(Clone, Copy, Debug)]
enum Link {
    /// Nothing follows: no event is taken until a `Head`.
    Apart,
    /// A subscription is asked for, and its `Head` has not come.
    Subscribing,
    /// Events follow the `Head` whose `next` is `head`, with at most one
    /// backward read in flight.
    Following { head: Seq, reading: Option<Reading> },
}

/// Result of [`Mirror::apply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventOutcome {
    /// Ignored because the subscription has not received a `Head` yet.
    Ignored,
    /// A live record arrived out of sequence; the mirror lost its live state
    /// and will re-subscribe.
    Gap,
    /// The event was applied cleanly. `joined` is `Some(true)` if an
    /// `Event::Head` joined onto the existing window, `Some(false)` if it
    /// replaced the window, and `None` for non-`Head` events.
    Applied { joined: Option<bool> },
}

/// Result of [`Mirror::page`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageOutcome {
    /// `tag` did not match this mirror's in-flight read.
    Unmatched,
    /// The page was prepended to the window. `advanced` is whether `first`
    /// moved earlier (it may not if trimming immediately reclaimed it).
    Applied { advanced: bool },
    /// The page did not join the window boundary or violated the requested limit.
    Disjoint,
    /// Adding the page would exceed the window's bytes. Any pending prompt in
    /// the page was still settled, but the window did not grow.
    Oversize,
}

/// What [`Mirror::want`] wants the client to do.
#[derive(Clone, Debug, PartialEq)]
pub enum WantStep {
    /// Send this protocol request.
    Send(Up),
    /// The window's record bound stopped reading further back.
    Capped,
    /// Nothing is needed right now.
    Idle,
}

/// One session as a client holds it.
pub struct Mirror {
    session: String,
    /// Records read back at a time.
    page: usize,
    max_records: usize,
    max_bytes: usize,
    /// Records `history.first()..history.next()`.
    records: VecDeque<Arc<Record>>,
    history: History,
    pub glance: Glance,
    pub status: Option<Status>,
    pub runtime: Runtime,
    pub stream: Stream,
    pub question: Option<Question>,
    pub fault: Option<WireError>,
    link: Link,
    /// The first record of the window a loss interrupted: after the next
    /// `Head`, the window is read back at least this far again. Set only by
    /// a loss after a `Head`, so it also says there is a window to catch up.
    resume: Option<Seq>,
    bytes: WindowBytes,
    capped: bool,
    trimmed: bool,
    oversize_at: Option<Seq>,
    answered: Option<String>,
    pending: Option<Pending>,
    status_ms: u64,
    dwell: Dwell,
    seen: Option<Seq>,
}

impl Mirror {
    pub fn new(session: impl Into<String>) -> Self {
        Self {
            session: session.into(),
            page: PAGE_RECORDS,
            max_records: usize::MAX,
            max_bytes: WINDOW_BYTES,
            records: VecDeque::new(),
            history: History::new(0),
            glance: Glance::default(),
            status: None,
            runtime: Runtime::default(),
            stream: Stream::default(),
            question: None,
            fault: None,
            link: Link::Apart,
            resume: None,
            bytes: WindowBytes::default(),
            capped: false,
            trimmed: false,
            oversize_at: None,
            answered: None,
            pending: None,
            status_ms: 0,
            dwell: Dwell::default(),
            seen: None,
        }
    }

    /// Keeps at most `records` records and `bytes` encoded bytes.
    /// Reads at most `page` records at a time.
    pub fn paged(mut self, page: usize) -> Self {
        self.page = page;
        self
    }

    pub fn bounded(mut self, records: usize, bytes: usize) -> Self {
        self.max_records = records;
        self.max_bytes = bytes;
        self
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn window_bytes(&self) -> usize {
        self.bytes.total
    }

    fn held(&self) -> usize {
        (self.history.next() - self.history.first()) as usize
    }

    /// `next` of the current subscription's `Head`, if it is followed.
    pub fn head(&self) -> Option<Seq> {
        match self.link {
            Link::Following { head, .. } => Some(head),
            Link::Apart | Link::Subscribing => None,
        }
    }

    /// Whether a backward read is in flight.
    pub fn reading(&self) -> bool {
        matches!(
            self.link,
            Link::Following {
                reading: Some(_),
                ..
            }
        )
    }

    /// The backward read in flight, taken if it went out under `tag`.
    fn read(&mut self, tag: u64) -> Option<Reading> {
        match &mut self.link {
            Link::Following { reading, .. } => reading.take_if(|reading| reading.tag == tag),
            Link::Apart | Link::Subscribing => None,
        }
    }

    pub fn capped(&self) -> bool {
        self.capped
    }

    pub fn trimmed(&self) -> bool {
        self.trimmed
    }

    /// Whether an earlier page could still fit within record/oversize bounds.
    pub fn earlier_fits(&self) -> bool {
        self.oversize_at != Some(self.history.first()) && self.held() < self.max_records
    }

    pub fn status_ms(&self) -> u64 {
        self.status_ms
    }

    pub fn seen(&self) -> Option<Seq> {
        self.seen
    }

    pub fn forget_dwell(&mut self) {
        self.dwell.forget();
    }

    pub fn pending(&self) -> Option<&Pending> {
        self.pending.as_ref()
    }

    pub fn answered(&self) -> Option<&str> {
        self.answered.as_deref()
    }

    /// Records that the user answered `call`, preventing duplicate answers
    /// until the owner clears the question.
    pub fn mark_answered(&mut self, call: String) {
        self.answered = Some(call);
    }

    /// The call id of the waiting question if this client has not answered it.
    pub fn unanswered(&self) -> Option<&str> {
        let call = self.question.as_ref()?.call.as_str();
        (self.answered.as_deref() != Some(call)).then_some(call)
    }

    /// Begins tracking an outbound prompt under the next of `tag` and
    /// returns the `Up::Prompt` to send.
    pub fn send_prompt(
        &mut self,
        tag: &mut u64,
        key: u64,
        text: String,
        load: Vec<String>,
        files: Vec<Attached>,
        generation: u64,
    ) -> Up {
        *tag = tag.saturating_add(1);
        let pending = Pending {
            tag: *tag,
            key,
            text,
            load,
            files,
            at: self.history.next(),
            uncertain: false,
            sent_in: generation,
        };
        let up = pending.prompt(&self.session);
        self.pending = Some(pending);
        up
    }

    /// Takes the pending prompt `Down::Done` or `Down::Failed` answers under `tag`.
    pub fn settle(&mut self, tag: u64) -> Option<Pending> {
        self.pending.take_if(|pending| pending.tag == tag)
    }

    /// Removes and returns any pending prompt (e.g. when stranding on session
    /// departure).
    pub fn take_pending(&mut self) -> Option<Pending> {
        self.pending.take()
    }

    /// Sends the pending prompt again under the next of `tag`, on connection
    /// `generation`.
    pub fn retry_prompt(&mut self, tag: &mut u64, generation: u64) -> Option<Up> {
        let pending = self.pending.as_mut()?;
        *tag = tag.saturating_add(1);
        pending.tag = *tag;
        pending.sent_in = generation;
        pending.uncertain = false;
        Some(pending.prompt(&self.session))
    }

    /// Retries the pending prompt once per `generation`, once the window
    /// reaches back to where it was sent.
    pub fn replay_pending(&mut self, tag: &mut u64, generation: u64) -> Option<Up> {
        let pending = self.pending.as_ref()?;
        let apart = self.head().is_none();
        if apart || pending.sent_in == generation || self.history.first() > pending.at {
            return None;
        }
        self.retry_prompt(tag, generation)
    }

    /// Applies what the owner says of the session; `bytes` is its encoded size.
    pub fn apply(
        &mut self,
        event: Event,
        client: Option<&str>,
        now_ms: u64,
        bytes: usize,
    ) -> EventOutcome {
        let joined = match event {
            Event::Head {
                next,
                glance,
                status,
                runtime,
                catchup,
            } => {
                // What was held is kept when `catchup` bridges
                // `history.next()..next` cleanly. `glance` is already at
                // `next`, so `catchup` is never re-applied to it. A first
                // `Head` (none before, no loss after one) replaces.
                let held = self.head().is_some() || self.resume.is_some();
                let joins =
                    held && self.history.next().checked_add(catchup.len() as Seq) == Some(next);
                if joins {
                    if !catchup.is_empty() {
                        self.bytes.add(next - 1, bytes);
                    }
                    self.settle_inputs(&catchup, client);
                    for record in catchup {
                        self.history.push(&record);
                        self.records.push_back(record);
                    }
                } else {
                    self.records.clear();
                    self.history = History::new(next);
                    self.bytes = WindowBytes::default();
                    self.trimmed = false;
                }

                self.link = Link::Following {
                    head: next,
                    reading: None,
                };
                self.capped = false;
                self.oversize_at = None;
                self.status_ms = now_ms;
                self.glance = *glance;
                self.runtime = runtime;
                self.stream = Stream::default();
                self.question = None;
                self.fault = None;
                self.set(status);

                if let (Some(client), Some(pending)) = (client, self.pending.as_mut()) {
                    let queue = &self.glance.queue;
                    if queue
                        .iter()
                        .any(|input| input.client == client && input.key == pending.key)
                    {
                        self.pending = None;
                    } else {
                        pending.uncertain = next > pending.at;
                    }
                }
                Some(joins)
            }

            _ if self.head().is_none() => return EventOutcome::Ignored,

            Event::Record { seq, record } => {
                if seq != self.history.next() {
                    self.lose();
                    return EventOutcome::Gap;
                }

                self.bytes.add(seq, bytes);
                self.settle_inputs(std::slice::from_ref(&record), client);
                self.glance.apply(&record);
                self.stream.record(&record);
                // A turn beginning is the session running: whatever it
                // faulted with is over, and its end is the history's to say.
                if matches!(record.as_ref(), Record::Started { .. }) {
                    self.fault = None;
                }
                self.history.push(&record);
                self.records.push_back(record);
                None
            }

            Event::Live(Live::Asked { call, why, loads }) => {
                self.question = Some(Question { call, why, loads });
                None
            }
            Event::Live(live) => {
                self.stream.live(&live);
                None
            }

            Event::Status { status, runtime } => {
                self.status_ms = now_ms;
                self.runtime = runtime;
                // A status is a turn's, and a turn is the session running:
                // a fault stands only until one does again.
                if status.is_some() {
                    self.fault = None;
                }
                self.set(status);
                None
            }
            Event::Fault(error) => {
                self.fault = Some(error);
                None
            }
            // The draft of the session is the view's: a client of this
            // library keeps no copy of what a person typed.
            Event::Draft { .. } => None,
        };

        self.trim(self.max_bytes);
        if self.question.is_none() {
            self.answered = None;
        }

        EventOutcome::Applied { joined }
    }

    fn set(&mut self, status: Option<Status>) {
        let asking = matches!(&status, Some(status) if status.phase == Phase::Approval);
        if !asking {
            self.question = None;
        }
        self.status = status;
    }

    /// Takes records read back from `from` under `tag`; `bytes` is their
    /// encoded size. They are kept if they end where the window begins:
    /// anything else answers a question no longer asked.
    pub fn page(
        &mut self,
        tag: u64,
        from: Seq,
        records: Vec<Arc<Record>>,
        client: Option<&str>,
        bytes: usize,
    ) -> PageOutcome {
        let Some(reading) = self.read(tag) else {
            return PageOutcome::Unmatched;
        };

        let first = self.history.first();
        if reading.before != first
            || records.is_empty()
            || records.len() > reading.limit
            || from.checked_add(records.len() as Seq) != Some(first)
        {
            self.capped = true;
            return PageOutcome::Disjoint;
        }

        self.settle_inputs(&records, client);
        if self.bytes.total.saturating_add(bytes) > self.max_bytes {
            self.capped = true;
            self.oversize_at = Some(first);
            return PageOutcome::Oversize;
        }

        self.bytes.add(first - 1, bytes);
        for record in records.into_iter().rev() {
            self.records.push_front(record);
        }
        self.history = History::of(from, self.records.make_contiguous());
        self.trim(self.max_bytes);

        let advanced = self.history.first() < first;
        PageOutcome::Applied { advanced }
    }

    /// Settles a failed `Up::Read` request matching `tag`.
    pub fn settle_read_failed(&mut self, tag: u64) -> bool {
        let own = self.read(tag).is_some();
        self.capped |= own;
        own
    }

    /// The next request to send under the next of `tag`, one in flight at a
    /// time: a subscription when none follows, else a backward read. `more`
    /// says the user wants to see further back than the tree goes; without
    /// it, a window is read back only until it shows a turn.
    pub fn want(&mut self, tag: &mut u64, more: bool) -> WantStep {
        let head = match self.link {
            Link::Apart => {
                self.link = Link::Subscribing;
                return WantStep::Send(Up::Subscribe {
                    session: self.session.clone(),
                    after: self.resume.map(|_| self.history.next()),
                });
            }
            Link::Following {
                head,
                reading: None,
            } => head,
            // One request at a time.
            Link::Subscribing | Link::Following { .. } => return WantStep::Idle,
        };
        if self.capped && !more {
            return WantStep::Idle;
        }

        // A reconnect reads back what the loss took from the screen, and a
        // pending prompt back to where it was sent, not only until some turn
        // shows: that would drop the history the person already had.
        let first = self.history.first();
        let shows = self.history.whole() && !self.history.nodes().is_empty();
        let reconcile = self
            .pending
            .as_ref()
            .is_some_and(|pending| first > pending.at);
        let enough = shows && !reconcile && self.resume.is_none_or(|resume| first <= resume);
        if first == 0 || (enough && !more) {
            return WantStep::Idle;
        }

        let limit = (first as usize)
            .min(self.page)
            .min(self.max_records.saturating_sub(self.held()));
        if limit == 0 {
            self.capped = true;
            return WantStep::Capped;
        }

        *tag = tag.saturating_add(1);
        let reading = Some(Reading {
            tag: *tag,
            before: first,
            limit,
        });
        self.link = Link::Following { head, reading };

        WantStep::Send(Up::Read {
            tag: *tag,
            session: self.session.clone(),
            before: first,
            limit,
        })
    }

    /// Keeps the window within its record bound and `max_bytes`, dropping
    /// its beginning. Where the log is stays; the tree is folded from what
    /// is kept, so a turn shows when the window holds it whole. Returns
    /// whether anything went.
    pub fn trim(&mut self, max_bytes: usize) -> bool {
        let (first, next) = (self.history.first(), self.history.next());
        let keep = first.max(next.saturating_sub(self.max_records as Seq));
        let keep = self.bytes.fit(keep, max_bytes);
        if keep <= first {
            return false;
        }

        self.records.drain(..(keep - first) as usize);
        self.history = History::of(keep, self.records.make_contiguous());
        self.resume = self.resume.map(|resume| resume.max(keep));
        self.trimmed = true;
        self.capped = true;
        true
    }

    /// The connection went, or an event did not follow the last. The
    /// records are kept; what only a live connection tells is not, nothing
    /// is taken until the next `Head`, and a pending prompt is uncertain.
    /// After a gap `Done`/`Failed` still settle it, and the `Head` that
    /// follows decides its uncertainty again.
    pub fn lose(&mut self) {
        if self.head().is_some() {
            self.resume = Some(self.history.first());
        }
        self.link = Link::Apart;
        self.status = None;
        self.runtime = Runtime::default();
        self.stream = Stream::default();
        self.question = None;
        self.answered = None;
        self.dwell.forget();
        if let Some(pending) = self.pending.as_mut() {
            pending.uncertain = true;
        }
    }

    /// Samples what is in sight at `now_ms` and returns `Up::Seen` once the
    /// end has dwelled long enough.
    pub fn sample_seen(&mut self, in_sight: Option<Seq>, now_ms: u64) -> Option<Up> {
        let seq = self.dwell.sample(in_sight, now_ms)?;
        self.seen = Some(seq);
        Some(Up::Seen {
            session: self.session.clone(),
            seq,
        })
    }

    /// When the watched end will count as seen, if one is being watched.
    pub fn seen_due(&self) -> Option<u64> {
        self.dwell.due()
    }

    /// A record of `records` that is the session taking the pending prompt settles it.
    fn settle_inputs(&mut self, records: &[Arc<Record>], client: Option<&str>) {
        let takes = |record: &Arc<Record>| match (&**record, &self.pending, client) {
            (Record::Input(input), Some(pending), Some(client)) => {
                input.client == client && input.key == pending.key
            }
            _ => false,
        };
        if records.iter().any(takes) {
            self.pending = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{dwell::DWELL_MS, protocol::Glance, record::Accepted};
    use lh_core::{conversation::Message, record::InputOrigin, time::Wall};

    const CLIENT: Option<&str> = Some("0123456789abcdef");

    fn head_with(next: Seq, queue: Vec<Accepted>) -> Event {
        let glance = Glance {
            queue,
            ..Glance::default()
        };
        Event::Head {
            next,
            glance: Box::new(glance),
            status: None,
            runtime: Runtime::default(),
            catchup: Vec::new(),
        }
    }

    fn head(next: Seq) -> Event {
        head_with(next, Vec::new())
    }

    fn accepted(key: u64) -> Accepted {
        Accepted {
            id: key,
            client: CLIENT.unwrap().into(),
            key,
            text: "hello".into(),
            own: None,
            files: Vec::new(),
            at_ms: Wall::from_millis(10),
            origin: InputOrigin::View,
        }
    }

    fn input(key: u64) -> Arc<Record> {
        Arc::new(Record::Input(accepted(key)))
    }

    fn message(text: &str) -> Arc<Record> {
        Arc::new(Record::Message {
            message: Box::new(Message::user(text.into())),
            input: None,
            completions: Vec::new(),
        })
    }

    fn record(seq: Seq, record: Arc<Record>) -> Event {
        Event::Record { seq, record }
    }

    /// The tag and `(before, limit)` of the read `mirror` wants next.
    fn read(mirror: &mut Mirror, tag: &mut u64, more: bool) -> (u64, Seq, usize) {
        let WantStep::Send(Up::Read {
            tag, before, limit, ..
        }) = mirror.want(tag, more)
        else {
            panic!("expected a read");
        };
        (tag, before, limit)
    }

    fn subscribe(after: Option<Seq>) -> WantStep {
        WantStep::Send(Up::Subscribe {
            session: "s1".into(),
            after,
        })
    }

    #[test]
    fn window_bytes_counts_batches_until_last_record_leaves() {
        let mut bytes = WindowBytes::default();
        bytes.add(4, 6);
        bytes.add(5, 4);
        assert_eq!((bytes.fit(3, 10), bytes.total), (3, 10));
        assert_eq!((bytes.fit(3, 9), bytes.total), (5, 4));
        assert_eq!((bytes.fit(6, 9), bytes.total), (6, 0));
    }

    #[test]
    fn subscribes_reads_and_resubscribes_after_a_gap() {
        let mut mirror = Mirror::new("s1");
        let mut tag = 0;
        mirror.lose();
        assert_eq!(mirror.want(&mut tag, false), subscribe(None));
        assert_eq!(mirror.want(&mut tag, false), WantStep::Idle);

        let ignored = mirror.apply(record(0, message("x")), CLIENT, 0, 50);
        assert_eq!(ignored, EventOutcome::Ignored);
        let joined = Some(false);
        assert_eq!(
            mirror.apply(head(2), CLIENT, 100, 0),
            EventOutcome::Applied { joined }
        );
        assert_eq!((mirror.head(), mirror.status_ms()), (Some(2), 100));

        let (read_tag, before, limit) = read(&mut mirror, &mut tag, false);
        assert_eq!((before, limit), (2, 2));
        let page = vec![message("a"), message("b")];
        let outcome = mirror.page(read_tag, 0, page, CLIENT, 100);
        assert_eq!(outcome, PageOutcome::Applied { advanced: true });
        assert_eq!((mirror.held(), mirror.window_bytes()), (2, 100));

        let gap = mirror.apply(record(5, message("gap")), CLIENT, 200, 50);
        assert_eq!(gap, EventOutcome::Gap);
        assert_eq!(mirror.head(), None);
        assert_eq!(mirror.want(&mut tag, false), subscribe(Some(2)));
    }

    #[test]
    fn bounds_trim_oldest_batches_reject_oversize_pages_and_reset_on_a_new_window() {
        let mut mirror = Mirror::new("s1").paged(4).bounded(10, 100);
        mirror.apply(head(2), CLIENT, 0, 0);
        mirror.apply(record(2, message("r2")), CLIENT, 1, 60);
        mirror.apply(record(3, message("r3")), CLIENT, 2, 60);
        assert!(mirror.trimmed());
        assert_eq!((mirror.window_bytes(), mirror.history().first()), (60, 3));

        let mut tag = 0;
        let (read_tag, ..) = read(&mut mirror, &mut tag, true);
        let page = vec![message("0"), message("1"), message("2")];
        assert_eq!(
            mirror.page(read_tag, 0, page, CLIENT, 50),
            PageOutcome::Oversize
        );
        assert!(!mirror.earlier_fits());
        assert_eq!(mirror.window_bytes(), 60);

        // A window that replaces the old one is whole again.
        mirror.lose();
        mirror.apply(head(5), CLIENT, 10, 0);
        assert!(!mirror.trimmed());
        assert_eq!(mirror.window_bytes(), 0);

        // Reading back stops at the record bound.
        let mut mirror = Mirror::new("s1").bounded(4, usize::MAX);
        mirror.apply(head(10), CLIENT, 0, 0);
        let (read_tag, before, limit) = read(&mut mirror, &mut tag, true);
        assert_eq!((before, limit), (10, 4));
        let page = (6..10).map(|_| message("r")).collect();
        mirror.page(read_tag, 6, page, CLIENT, 1);
        assert_eq!(mirror.want(&mut tag, true), WantStep::Capped);
    }

    #[test]
    fn a_page_or_a_failure_that_does_not_answer_the_read_in_flight_is_refused() {
        use PageOutcome::{Disjoint, Unmatched};
        let reading = || {
            let mut mirror = Mirror::new("s1").paged(2);
            mirror.apply(head(4), CLIENT, 0, 0);
            mirror.apply(record(4, message("4")), CLIENT, 0, 1);
            let (tag, ..) = read(&mut mirror, &mut 0, false);
            (mirror, tag)
        };

        // (another tag, the window trimmed meanwhile, from, records)
        for (other, trim, from, len, outcome) in [
            (1, false, 2, 2, Unmatched),
            (0, true, 3, 2, Disjoint),
            (0, false, 1, 2, Disjoint),
            (0, false, 1, 3, Disjoint),
            (0, false, 4, 0, Disjoint),
        ] {
            let (mut mirror, tag) = reading();
            if trim {
                mirror.trim(0);
            }
            let records = (0..len).map(|_| message("r")).collect();
            assert_eq!(mirror.page(tag + other, from, records, CLIENT, 1), outcome);
            assert_eq!(mirror.capped(), outcome == Disjoint);
        }

        let (mut mirror, tag) = reading();
        assert!(!mirror.settle_read_failed(tag + 1));
        assert!(mirror.settle_read_failed(tag) && mirror.capped() && !mirror.reading());
    }

    fn attached() -> Attached {
        Attached {
            id: "a".repeat(64),
            name: "shot.png".into(),
        }
    }

    #[test]
    fn after_a_gap_a_pending_prompt_settles_by_tag_or_by_the_catchup_of_a_joining_head() {
        let mut mirror = Mirror::new("s1");
        mirror.apply(head(0), CLIENT, 0, 0);
        let mut tag = 0;
        mirror.send_prompt(&mut tag, 7, "hello".into(), Vec::new(), Vec::new(), 1);
        let gap = mirror.apply(record(5, message("x")), CLIENT, 0, 1);
        assert_eq!(gap, EventOutcome::Gap);
        assert!(mirror.pending().unwrap().uncertain);
        assert!(mirror.settle(tag).is_some());

        mirror.send_prompt(&mut tag, 8, "again".into(), Vec::new(), Vec::new(), 1);
        let head = Event::Head {
            next: 2,
            glance: Box::default(),
            status: None,
            runtime: Runtime::default(),
            catchup: vec![message("0"), input(8)],
        };
        let joined = Some(true);
        assert_eq!(
            mirror.apply(head, CLIENT, 0, 30),
            EventOutcome::Applied { joined }
        );
        assert!(mirror.pending().is_none());

        // Charged through its last record: trimming it drops the whole batch.
        assert_eq!(mirror.window_bytes(), 30);
        assert!(mirror.trim(29));
        assert_eq!(mirror.history().first(), 2);
    }

    #[test]
    fn pending_prompt_settles_on_done_or_input_and_replays_once_per_connection() {
        let mut mirror = Mirror::new("s1");
        mirror.apply(head(1), CLIENT, 0, 0);

        let mut tag = 9;
        let up = mirror.send_prompt(
            &mut tag,
            1,
            "hello".into(),
            vec!["skill/a.md".into()],
            vec![attached()],
            1,
        );
        let Up::Prompt {
            tag: 10,
            key: 1,
            load,
            files,
            ..
        } = up
        else {
            panic!("expected a prompt, got {up:?}");
        };
        assert_eq!(load, ["skill/a.md"]);
        assert_eq!(files, [attached()]);
        assert!(mirror.settle(10).is_some());
        assert!(mirror.pending().is_none());

        mirror.send_prompt(&mut tag, 2, "again".into(), Vec::new(), vec![attached()], 1);
        mirror.lose();
        assert!(mirror.pending().unwrap().uncertain);
        mirror.apply(head(1), CLIENT, 10, 0);
        tag = 20;
        let replayed = mirror.replay_pending(&mut tag, 2);
        assert!(
            matches!(
                &replayed,
                Some(Up::Prompt {
                    tag: 21,
                    key: 2,
                    files,
                    ..
                }) if files == &[attached()]
            ),
            "an upload survives the replay: {replayed:?}"
        );
        assert!(!mirror.pending().unwrap().uncertain);
        assert_eq!(mirror.replay_pending(&mut tag, 2), None);

        mirror.apply(record(1, input(2)), CLIENT, 20, 40);
        assert!(mirror.pending().is_none());
    }

    #[test]
    fn answered_deduplicates_question_and_dwell_emits_seen() {
        let mut mirror = Mirror::new("s1");
        mirror.apply(head(1), CLIENT, 0, 0);
        let asked = Live::Asked {
            call: "c1".into(),
            why: "rule".into(),
            loads: Vec::new(),
        };
        mirror.apply(Event::Live(asked), CLIENT, 1, 0);
        assert_eq!(mirror.unanswered(), Some("c1"));
        mirror.mark_answered("c1".into());
        assert_eq!(mirror.unanswered(), None);

        assert_eq!(mirror.sample_seen(Some(4), 100), None);
        assert_eq!(mirror.seen_due(), Some(100 + DWELL_MS));
        let seen = mirror.sample_seen(Some(4), 100 + DWELL_MS);
        assert!(matches!(seen, Some(Up::Seen { seq: 4, .. })));
        assert_eq!(mirror.seen(), Some(4));
    }

    #[test]
    fn a_pending_prompt_reconciles_after_a_new_window_by_page_replay_or_queue() {
        // Each case: a prompt sent at 1, then a Head at 3 after a loss.
        let lost = |key| {
            let mut mirror = Mirror::new("s1");
            mirror.apply(head(1), CLIENT, 0, 0);
            mirror.send_prompt(&mut 9, key, "hello".into(), Vec::new(), Vec::new(), 1);
            mirror.lose();
            mirror
        };

        // The page that reaches back holds its input: settled.
        let mut mirror = lost(1);
        mirror.apply(head(3), CLIENT, 10, 0);
        assert!(mirror.pending().unwrap().uncertain);
        let mut tag = 20;
        assert_eq!(mirror.replay_pending(&mut tag, 2), None, "reconcile first");
        let (read_tag, before, limit) = read(&mut mirror, &mut tag, false);
        assert_eq!((before, limit), (3, 3));
        mirror.page(
            read_tag,
            0,
            vec![message("0"), input(1), message("2")],
            CLIENT,
            1,
        );
        assert!(mirror.pending().is_none());

        // It does not: replayed once the window reaches back to it.
        let mut mirror = lost(2);
        mirror.apply(head(3), CLIENT, 10, 0);
        let (read_tag, ..) = read(&mut mirror, &mut tag, false);
        mirror.page(
            read_tag,
            0,
            vec![message("0"), message("1"), message("2")],
            CLIENT,
            1,
        );
        let replayed = mirror.replay_pending(&mut tag, 2);
        assert!(matches!(replayed, Some(Up::Prompt { key: 2, .. })));

        // The Head's queue holds it: settled.
        let mut mirror = lost(3);
        mirror.apply(head_with(3, vec![accepted(3)]), CLIENT, 20, 0);
        assert!(mirror.pending().is_none());
    }

    /// A fault stands only while the session does not run: a turn beginning
    /// again, or a status of one, is the evidence that it does.
    #[test]
    fn a_fault_goes_when_the_session_runs_again() {
        fn faulted() -> Mirror {
            let mut mirror = Mirror::new("s1");
            mirror.apply(head(0), CLIENT, 0, 0);
            mirror.apply(Event::Fault(WireError::code("IoError")), CLIENT, 0, 0);
            assert!(mirror.fault.is_some());

            mirror
        }

        // Nothing of a session at rest says it runs: an idle status leaves
        // the fault where it is, and so does a record of the turn that ended.
        let mut mirror = faulted();
        mirror.apply(
            Event::Status {
                status: None,
                runtime: Runtime::default(),
            },
            CLIENT,
            1,
            0,
        );
        assert!(mirror.fault.is_some());
        mirror.apply(record(0, message("up to")), CLIENT, 2, 0);
        assert!(mirror.fault.is_some());

        // A turn beginning is, and its end says what became of it.
        let mut mirror = faulted();
        mirror.apply(
            record(
                0,
                Arc::new(Record::Started {
                    turn: 1,
                    at_ms: Wall::from_millis(10),
                }),
            ),
            CLIENT,
            3,
            0,
        );
        assert!(mirror.fault.is_none());

        // So is a status of a turn: only a run has one.
        let mut mirror = faulted();
        mirror.apply(
            Event::Status {
                status: Some(lh_core::status::Status {
                    run: 1,
                    phase: lh_core::status::Phase::Requested,
                    phase_elapsed_ms: 0,
                    turn_started_unix_ms: Wall::from_millis(0),
                    turn_elapsed_ms: 0,
                    attempt: 1,
                    retry: None,
                    call: None,
                }),
                runtime: Runtime::default(),
            },
            CLIENT,
            4,
            0,
        );
        assert!(mirror.fault.is_none());

        // A head is the session the client joined, whatever it was before.
        let mut mirror = faulted();
        mirror.apply(head(0), CLIENT, 5, 0);
        assert!(mirror.fault.is_none());
    }
}
