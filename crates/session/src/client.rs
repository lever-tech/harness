//! Shared portable client-side session tracking.
//!
//! Encapsulates [`Mirror`] with bounded [`WindowBytes`] accounting,
//! subscription and backward-read tag tracking, gap detection, approval
//! deduplication, [`Pending`] prompt lifecycle, and [`Dwell`] → [`Up::Seen`].
//! Everything here is pure values with zero I/O and zero UI types.

use crate::{
    dwell::Dwell,
    protocol::{Event, Mirror, PAGE_RECORDS, Up, Want},
    record::{Accepted, Record, Seq},
};
use serde::Serialize;
use std::{collections::BTreeMap, io, sync::Arc};

/// Default byte bound for a single mirror window when a client does not supply
/// a tighter budget.
pub const DEFAULT_WINDOW_BYTES: usize = 128 * 1024 * 1024;

/// Bounds governing one [`TrackedMirror`]'s history window and paging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowLimits {
    /// Records requested per [`Up::Read`].
    pub page: usize,
    /// Maximum records retained in the window (`None` = bounded only by `max_bytes`).
    pub max_records: Option<usize>,
    /// Maximum encoded bytes retained in this mirror's window.
    pub max_bytes: usize,
    /// Maximum pages read per backfill or reconciliation (`None` = unbounded).
    pub max_pages: Option<u32>,
}

impl Default for WindowLimits {
    fn default() -> Self {
        Self {
            page: PAGE_RECORDS,
            max_records: None,
            max_bytes: DEFAULT_WINDOW_BYTES,
            max_pages: None,
        }
    }
}

/// Encoded live records and pages, charged through the last record of each
/// batch. A partially retained page still carries its whole charge until its
/// last record leaves the window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowBytes {
    batches: BTreeMap<Seq, usize>,
    total: usize,
}

impl WindowBytes {
    /// Total encoded bytes currently charged to the window.
    pub fn total(&self) -> usize {
        self.total
    }

    /// Charges `bytes` to the batch ending at record `through`.
    pub fn add(&mut self, through: Seq, bytes: usize) {
        let previous = self.batches.insert(through, bytes).unwrap_or(0);
        self.total = self.total.saturating_sub(previous).saturating_add(bytes);
    }

    /// Drops charges for batches whose last record is before `first`.
    pub fn drop_before(&mut self, first: Seq) {
        while self
            .batches
            .first_key_value()
            .is_some_and(|(seq, _)| *seq < first)
        {
            if let Some((_, bytes)) = self.batches.pop_first() {
                self.total = self.total.saturating_sub(bytes);
            }
        }
    }

    /// Advances `first` until total charged bytes fit within `limit`.
    pub fn fit(&mut self, mut first: Seq, limit: usize) -> Seq {
        self.drop_before(first);
        while self.total > limit {
            let Some((through, bytes)) = self.batches.pop_first() else {
                break;
            };
            self.total = self.total.saturating_sub(bytes);
            first = through.saturating_add(1);
        }
        first
    }

    /// Resets all charges.
    pub fn clear(&mut self) {
        self.batches.clear();
        self.total = 0;
    }
}

/// Zero-allocation encoded JSON byte counter for records when a client does not
/// have raw wire bytes on hand.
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
    pub key: u64,
    pub text: String,
    pub load: Vec<String>,
    /// Where the window ended when it was sent: what a reconciliation reads
    /// back to after a reconnect.
    pub at: Seq,
    /// Nothing has established whether the session took it.
    pub uncertain: bool,
    /// The connection generation its line last went out on: one replay per
    /// connection.
    pub sent_in: u64,
}

impl Pending {
    pub fn new(
        tag: u64,
        key: u64,
        text: String,
        load: Vec<String>,
        at: Seq,
        generation: u64,
    ) -> Self {
        Self {
            tag,
            key,
            text,
            load,
            at,
            uncertain: false,
            sent_in: generation,
        }
    }

    /// The protocol message to send for `session`, the first time or on replay.
    pub fn prompt(&self, session: &str) -> Up {
        Up::Prompt {
            tag: self.tag,
            session: session.to_owned(),
            key: self.key,
            text: self.text.clone(),
            load: self.load.clone(),
        }
    }

    /// Updates tag and generation for a replay and returns the `Up::Prompt`.
    pub fn replay(&mut self, tag: u64, generation: u64, session: &str) -> Up {
        self.tag = tag;
        self.sent_in = generation;
        self.uncertain = false;
        self.prompt(session)
    }

    /// Whether `input` is the session's acceptance of this prompt from `client`.
    pub fn matches_input(&self, input: &Accepted, client: &str) -> bool {
        input.client == client && input.key == self.key
    }
}

/// An in-flight backward page read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub tag: u64,
    pub before: Seq,
    pub limit: usize,
}

/// Result of applying an [`Event`] to a [`TrackedMirror`].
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

/// Result of applying a [`Down::Page`](crate::protocol::Down::Page) to a
/// [`TrackedMirror`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageOutcome {
    /// `tag` did not match this mirror's in-flight read.
    Unmatched,
    /// The page was prepended to the window. `advanced` is whether `first`
    /// moved earlier (it may not if trimming immediately reclaimed it).
    Applied { advanced: bool },
    /// The page did not join the window boundary or violated the requested limit.
    Disjoint,
    /// Adding the page would exceed `limits.max_bytes`. Any pending prompt in
    /// the page was still settled, but the window did not grow.
    Oversize,
}

/// What [`TrackedMirror::next_request`] wants the client to do.
#[derive(Clone, Debug, PartialEq)]
pub enum WantStep {
    /// Send this protocol request.
    Send(Up),
    /// A window/page bound stopped reading further back.
    Capped,
    /// Nothing is needed right now.
    Idle,
}

/// One session as a client tracks it: [`Mirror`], bounded [`WindowBytes`],
/// subscription/read tags, approval deduplication, [`Pending`] prompt
/// lifecycle, and [`Dwell`] → [`Up::Seen`].
pub struct TrackedMirror {
    session: String,
    mirror: Mirror,
    limits: WindowLimits,
    window_bytes: WindowBytes,
    subscribing: bool,
    /// Whether the current subscription has received `Event::Head`.
    head: bool,
    /// `next` from the most recent `Event::Head`.
    head_next: Seq,
    reading: Option<Reading>,
    pages: u32,
    capped: bool,
    trimmed: bool,
    oversize_at: Option<Seq>,
    answered: Option<String>,
    pending: Option<Pending>,
    status_ms: u64,
    dwell: Dwell,
    seen: Option<Seq>,
}

impl TrackedMirror {
    pub fn new(session: String, limits: WindowLimits) -> Self {
        Self {
            session,
            mirror: Mirror::new(limits.page),
            limits,
            window_bytes: WindowBytes::default(),
            subscribing: false,
            head: false,
            head_next: 0,
            reading: None,
            pages: 0,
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

    pub fn session(&self) -> &str {
        &self.session
    }

    pub fn mirror(&self) -> &Mirror {
        &self.mirror
    }

    pub fn limits(&self) -> WindowLimits {
        self.limits
    }

    pub fn window_bytes(&self) -> usize {
        self.window_bytes.total()
    }

    /// Number of records currently held in the window.
    pub fn held(&self) -> usize {
        let history = self.mirror.history();
        (history.next() - history.first()) as usize
    }

    /// Whether the current subscription has received `Event::Head`.
    pub fn has_head(&self) -> bool {
        self.head
    }

    /// `next` reported by the most recent `Event::Head`.
    pub fn head_next(&self) -> Seq {
        self.head_next
    }

    pub fn reading(&self) -> Option<Reading> {
        self.reading
    }

    pub fn is_subscribing(&self) -> bool {
        self.subscribing
    }

    pub fn capped(&self) -> bool {
        self.capped
    }

    pub fn trimmed(&self) -> bool {
        self.trimmed
    }

    pub fn oversize_at(&self) -> Option<Seq> {
        self.oversize_at
    }

    /// Whether an earlier page could still fit within record/oversize bounds.
    pub fn earlier_fits(&self) -> bool {
        let first = self.mirror.history().first();
        self.oversize_at != Some(first)
            && self.limits.max_records.is_none_or(|max| self.held() < max)
    }

    /// Whether the mirror is currently following live events (not needing a
    /// subscribe).
    pub fn follows(&self) -> bool {
        !matches!(self.mirror.want(false), Some(Want::Subscribe { .. }))
    }

    pub fn status_ms(&self) -> u64 {
        self.status_ms
    }

    pub fn seen(&self) -> Option<Seq> {
        self.seen
    }

    pub fn dwell(&self) -> &Dwell {
        &self.dwell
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

    /// The call id of the waiting question if it has not already been answered
    /// by this client.
    pub fn question(&self) -> Option<&str> {
        let call = self.mirror.question.as_ref()?.call.as_str();
        (self.answered.as_deref() != Some(call)).then_some(call)
    }

    /// Begins tracking an outbound prompt and returns the `Up::Prompt` to send.
    pub fn send_prompt(
        &mut self,
        tag: u64,
        key: u64,
        text: String,
        load: Vec<String>,
        generation: u64,
    ) -> Up {
        let pending = Pending::new(
            tag,
            key,
            text,
            load,
            self.mirror.history().next(),
            generation,
        );
        let up = pending.prompt(&self.session);
        self.pending = Some(pending);
        up
    }

    /// Settles a pending prompt when `Down::Done { tag }` arrives.
    pub fn settle_done(&mut self, tag: u64) -> bool {
        self.pending.take_if(|pending| pending.tag == tag).is_some()
    }

    /// Takes a pending prompt when `Down::Failed { tag, .. }` refuses it.
    pub fn settle_failed(&mut self, tag: u64) -> Option<Pending> {
        self.pending.take_if(|pending| pending.tag == tag)
    }

    /// Removes and returns any pending prompt (e.g. when stranding on session
    /// departure).
    pub fn take_pending(&mut self) -> Option<Pending> {
        self.pending.take()
    }

    /// Marks any pending prompt as uncertain.
    pub fn mark_pending_uncertain(&mut self) {
        if let Some(pending) = self.pending.as_mut() {
            pending.uncertain = true;
        }
    }

    /// Unconditionally replays the pending prompt under a new `tag` and
    /// `generation`.
    pub fn retry_prompt(&mut self, tag: u64, generation: u64) -> Option<Up> {
        let pending = self.pending.as_mut()?;
        Some(pending.replay(tag, generation, &self.session))
    }

    /// Replays the pending prompt once per `generation` once the window covers
    /// `pending.at`.
    pub fn replay_pending(&mut self, tag: &mut u64, generation: u64) -> Option<Up> {
        let first = self.mirror.history().first();
        let pending = self.pending.as_mut()?;
        if pending.sent_in == generation || first > pending.at {
            return None;
        }
        *tag = tag.saturating_add(1);
        Some(pending.replay(*tag, generation, &self.session))
    }

    /// Whether a pending prompt requires reading back to `pending.at` to
    /// reconcile whether the session already took it.
    pub fn needs_reconcile(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| self.mirror.history().first() > pending.at)
    }

    /// Resets the per-operation page counter (e.g. when the user explicitly
    /// requests another page of older history).
    pub fn reset_pages(&mut self) {
        self.pages = 0;
    }

    /// Applies a protocol `Event`. Pass `wire_bytes = Some(n)` when the caller
    /// has the raw wire line length, or `None` to compute encoded bytes.
    pub fn apply_event(
        &mut self,
        event: Event,
        client: Option<&str>,
        now_ms: u64,
        wire_bytes: Option<usize>,
    ) -> EventOutcome {
        if !self.head && !matches!(&event, Event::Head { .. }) {
            return EventOutcome::Ignored;
        }

        let mut joined = None;

        match &event {
            Event::Head {
                next,
                glance,
                catchup,
                ..
            } => {
                let joins = self.mirror.joins(*next, catchup.len());
                joined = Some(joins);

                if joins {
                    if !catchup.is_empty() {
                        let bytes = wire_bytes.unwrap_or_else(|| encoded_bytes(catchup));
                        self.window_bytes.add(*next - 1, bytes);
                        if let Some(client) = client {
                            for record in catchup {
                                if let Record::Input(input) = &**record {
                                    self.settle_input(input, client);
                                }
                            }
                        }
                    }
                } else {
                    self.window_bytes.clear();
                    self.trimmed = false;
                }

                self.subscribing = false;
                self.head = true;
                self.head_next = *next;
                self.pages = 0;
                self.reading = None;
                self.capped = false;
                self.oversize_at = None;
                self.status_ms = now_ms;

                if let Some(client) = client
                    && let Some(pending) = self.pending.as_ref()
                {
                    let queued = glance
                        .queue
                        .iter()
                        .any(|input| pending.matches_input(input, client));
                    if queued {
                        self.pending = None;
                    } else if let Some(pending) = self.pending.as_mut() {
                        pending.uncertain = *next > pending.at;
                    }
                }
            }

            Event::Status { .. } => {
                self.status_ms = now_ms;
            }

            Event::Record { seq, record } => {
                if *seq != self.mirror.history().next() {
                    self.lose_live();
                    return EventOutcome::Gap;
                }

                let bytes = wire_bytes.unwrap_or_else(|| encoded_bytes(&**record));
                self.window_bytes.add(*seq, bytes);
                if let Some(client) = client
                    && let Record::Input(input) = &**record
                {
                    self.settle_input(input, client);
                }
            }

            Event::Live(_) | Event::Fault(_) => {}
        }

        self.mirror.apply(event);
        self.trim();

        if self.mirror.question.is_none() {
            self.answered = None;
        }

        EventOutcome::Applied { joined }
    }

    /// Applies a backward page response.
    pub fn apply_page(
        &mut self,
        tag: u64,
        from: Seq,
        records: Vec<Arc<Record>>,
        client: Option<&str>,
        wire_bytes: Option<usize>,
    ) -> PageOutcome {
        let Some(reading) = self.reading.take_if(|reading| reading.tag == tag) else {
            return PageOutcome::Unmatched;
        };

        let first = self.mirror.history().first();
        if reading.before != first
            || records.is_empty()
            || records.len() > reading.limit
            || from.checked_add(records.len() as Seq) != Some(first)
        {
            self.capped = true;
            return PageOutcome::Disjoint;
        }

        if let Some(client) = client {
            for record in &records {
                if let Record::Input(input) = &**record {
                    self.settle_input(input, client);
                }
            }
        }

        let bytes = wire_bytes.unwrap_or_else(|| encoded_bytes(&records));
        if self.window_bytes.total().saturating_add(bytes) > self.limits.max_bytes {
            self.capped = true;
            self.oversize_at = Some(first);
            return PageOutcome::Oversize;
        }

        self.window_bytes.add(first - 1, bytes);
        self.mirror.page(from, records);
        self.trim();

        let advanced = self.mirror.history().first() < first;
        PageOutcome::Applied { advanced }
    }

    /// Settles a failed `Up::Read` request matching `tag`.
    pub fn settle_read_failed(&mut self, tag: u64) -> bool {
        if self.reading.take_if(|reading| reading.tag == tag).is_some() {
            self.capped = true;
            return true;
        }
        false
    }

    /// Computes the next protocol request (`Up::Subscribe` or `Up::Read`), one
    /// in flight at a time.
    pub fn next_request(&mut self, tag: &mut u64, more: bool) -> WantStep {
        if !self.head {
            if !self.subscribing {
                let after = match self.mirror.want(false) {
                    Some(Want::Subscribe { after }) => after,
                    _ => None,
                };
                self.subscribing = true;
                return WantStep::Send(Up::Subscribe {
                    session: self.session.clone(),
                    after,
                });
            }
            return WantStep::Idle;
        }

        if self.reading.is_some() {
            return WantStep::Idle;
        }

        let reconcile = self.needs_reconcile();
        if self.capped && !more {
            return WantStep::Idle;
        }

        match self.mirror.want(more || reconcile) {
            Some(Want::Subscribe { after }) => {
                if !self.subscribing {
                    self.subscribing = true;
                    return WantStep::Send(Up::Subscribe {
                        session: self.session.clone(),
                        after,
                    });
                }
                WantStep::Idle
            }

            Some(Want::Read { before, limit }) => {
                let limit = match self.limits.max_records {
                    Some(max) => limit.min(max.saturating_sub(self.held())),
                    None => limit,
                };
                let page_capped = self.limits.max_pages.is_some_and(|max| self.pages >= max);

                if page_capped || limit == 0 {
                    self.capped = true;
                    return WantStep::Capped;
                }

                self.pages = self.pages.saturating_add(1);
                *tag = tag.saturating_add(1);
                self.reading = Some(Reading {
                    tag: *tag,
                    before,
                    limit,
                });

                WantStep::Send(Up::Read {
                    tag: *tag,
                    session: self.session.clone(),
                    before,
                    limit,
                })
            }

            None => WantStep::Idle,
        }
    }

    /// Keeps the window within `self.limits`. Returns whether any prefix was
    /// trimmed.
    pub fn trim(&mut self) -> bool {
        let history = self.mirror.history();
        let (first, next) = (history.first(), history.next());

        let keep = match self.limits.max_records {
            Some(max) => first.max(next.saturating_sub(max as u64)),
            None => first,
        };
        let keep = self.window_bytes.fit(keep, self.limits.max_bytes);
        if keep > first {
            self.mirror.trim_before(keep);
            self.trimmed = true;
            self.capped = true;
            return true;
        }
        false
    }

    /// Trims this mirror's window so its byte usage is at most `limit`. Used
    /// by multi-mirror pools to enforce a shared byte budget.
    pub fn trim_to_bytes(&mut self, limit: usize) -> bool {
        let first = self.mirror.history().first();
        let keep = self.window_bytes.fit(first, limit);
        if keep > first {
            self.mirror.trim_before(keep);
            self.trimmed = true;
            self.capped = true;
            return true;
        }
        false
    }

    /// Connection went: drops live state and marks any pending prompt
    /// uncertain. Cached records remain for catch-up on reconnect.
    pub fn lose(&mut self) {
        self.lose_live();
        self.mark_pending_uncertain();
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

    fn lose_live(&mut self) {
        self.mirror.lose();
        self.subscribing = false;
        self.head = false;
        self.head_next = 0;
        self.reading = None;
        self.pages = 0;
        self.answered = None;
        self.dwell.forget();
    }

    fn settle_input(&mut self, input: &Accepted, client: &str) {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.matches_input(input, client))
        {
            self.pending = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dwell::DWELL_MS,
        machine::Live,
        protocol::{Glance, Runtime},
        record::Record,
    };
    use lh_core::{
        conversation::{Message, Role},
        record::InputOrigin,
    };

    const CLIENT: &str = "0123456789abcdef";

    fn head(next: Seq) -> Event {
        Event::Head {
            next,
            glance: Box::new(Glance::default()),
            status: None,
            runtime: Runtime::default(),
            catchup: Vec::new(),
        }
    }

    fn input_record(client: &str, key: u64, text: &str) -> Arc<Record> {
        Arc::new(Record::Input(Accepted {
            id: key,
            client: client.into(),
            key,
            text: text.into(),
            own: None,
            files: Vec::new(),
            at_ms: 10,
            origin: InputOrigin::View,
        }))
    }

    fn message_record(text: &str) -> Arc<Record> {
        Arc::new(Record::Message {
            message: Box::new(Message {
                role: Role::User,
                content: Some(text.into()),
                tool_calls: Vec::new(),
                tool_call_id: None,
                reasoning: None,
                provider_state: None,
                result: None,
                prompt: None,
                files: Vec::new(),
                own: None,
            }),
            input: None,
        })
    }

    #[test]
    fn window_bytes_counts_batches_until_last_record_leaves() {
        let mut bytes = WindowBytes::default();
        bytes.add(4, 6);
        bytes.add(5, 4);
        assert_eq!(bytes.fit(3, 10), 3);
        assert_eq!(bytes.total(), 10);

        assert_eq!(bytes.fit(3, 9), 5);
        assert_eq!(bytes.total(), 4);
        assert_eq!(bytes.fit(6, 9), 6);
        assert_eq!(bytes.total(), 0);
    }

    #[test]
    fn tracked_mirror_subscribes_reads_and_detects_gaps() {
        let mut tm = TrackedMirror::new("s1".into(), WindowLimits::default());
        let mut tag = 0;

        assert_eq!(
            tm.next_request(&mut tag, false),
            WantStep::Send(Up::Subscribe {
                session: "s1".into(),
                after: None,
            })
        );
        assert_eq!(tm.next_request(&mut tag, false), WantStep::Idle);

        // Events before Head are ignored.
        assert_eq!(
            tm.apply_event(
                Event::Record {
                    seq: 0,
                    record: message_record("ignored"),
                },
                Some(CLIENT),
                0,
                Some(50),
            ),
            EventOutcome::Ignored
        );

        assert_eq!(
            tm.apply_event(head(2), Some(CLIENT), 100, Some(0)),
            EventOutcome::Applied {
                joined: Some(false)
            }
        );
        assert!(tm.has_head());
        assert_eq!(tm.status_ms(), 100);

        // Wants a backward page read for records 0..2.
        let WantStep::Send(Up::Read {
            tag: read_tag,
            before,
            limit,
            ..
        }) = tm.next_request(&mut tag, false)
        else {
            panic!("expected read request");
        };
        assert_eq!((before, limit), (2, 2));

        assert_eq!(
            tm.apply_page(
                read_tag,
                0,
                vec![message_record("a"), message_record("b")],
                Some(CLIENT),
                Some(100),
            ),
            PageOutcome::Applied { advanced: true }
        );
        assert_eq!(tm.held(), 2);
        assert_eq!(tm.window_bytes(), 100);

        // Out-of-order live record triggers gap and re-subscribe with after=Some(2).
        assert_eq!(
            tm.apply_event(
                Event::Record {
                    seq: 5,
                    record: message_record("gap"),
                },
                Some(CLIENT),
                200,
                Some(50),
            ),
            EventOutcome::Gap
        );
        assert!(!tm.has_head());
        assert_eq!(
            tm.next_request(&mut tag, false),
            WantStep::Send(Up::Subscribe {
                session: "s1".into(),
                after: Some(2),
            })
        );
    }

    #[test]
    fn window_bytes_bound_trims_oldest_batches_and_rejects_oversize_page() {
        let limits = WindowLimits {
            page: 4,
            max_records: Some(10),
            max_bytes: 100,
            max_pages: Some(4),
        };
        let mut tm = TrackedMirror::new("s1".into(), limits);
        tm.apply_event(head(2), Some(CLIENT), 0, Some(0));

        // Live records push over 100 bytes -> oldest batch trimmed.
        tm.apply_event(
            Event::Record {
                seq: 2,
                record: message_record("r2"),
            },
            Some(CLIENT),
            1,
            Some(60),
        );
        tm.apply_event(
            Event::Record {
                seq: 3,
                record: message_record("r3"),
            },
            Some(CLIENT),
            2,
            Some(60),
        );
        assert!(tm.trimmed());
        assert_eq!(tm.window_bytes(), 60);
        assert_eq!(tm.mirror().history().first(), 3);

        // Request an earlier page; an oversize page is rejected without growing window.
        let mut tag = 0;
        let WantStep::Send(Up::Read { tag: read_tag, .. }) = tm.next_request(&mut tag, true) else {
            panic!("expected read");
        };
        assert_eq!(
            tm.apply_page(
                read_tag,
                0,
                vec![
                    message_record("0"),
                    message_record("1"),
                    message_record("2")
                ],
                Some(CLIENT),
                Some(50)
            ),
            PageOutcome::Oversize
        );
        assert_eq!(tm.oversize_at(), Some(3));
        assert!(!tm.earlier_fits());
        assert_eq!(tm.window_bytes(), 60);

        // Pooled trim_to_bytes can shrink further.
        assert!(tm.trim_to_bytes(0));
        assert_eq!(tm.window_bytes(), 0);
        assert_eq!(tm.held(), 0);
    }

    #[test]
    fn pending_prompt_settles_on_done_or_input_and_becomes_uncertain_on_loss() {
        let mut tm = TrackedMirror::new("s1".into(), WindowLimits::default());
        tm.apply_event(head(1), Some(CLIENT), 0, Some(0));

        let up = tm.send_prompt(10, 1, "hello".into(), vec!["skill/a.md".into()], 1);
        assert_eq!(
            up,
            Up::Prompt {
                tag: 10,
                session: "s1".into(),
                key: 1,
                text: "hello".into(),
                load: vec!["skill/a.md".into()],
            }
        );
        assert!(tm.pending().is_some());

        // Settle via Down::Done.
        assert!(tm.settle_done(10));
        assert!(tm.pending().is_none());

        // Second prompt: connection lost -> uncertain -> replayed on new generation.
        tm.send_prompt(11, 2, "again".into(), Vec::new(), 1);
        tm.lose();
        assert!(tm.pending().unwrap().uncertain);

        // Head arrives at same seq=1 -> still pending, replayable on gen 2.
        tm.apply_event(head(1), Some(CLIENT), 10, Some(0));
        let mut tag = 20;
        let replayed = tm.replay_pending(&mut tag, 2);
        assert_eq!(
            replayed,
            Some(Up::Prompt {
                tag: 21,
                session: "s1".into(),
                key: 2,
                text: "again".into(),
                load: Vec::new(),
            })
        );
        assert!(!tm.pending().unwrap().uncertain);
        // Same generation will not replay a second time.
        assert_eq!(tm.replay_pending(&mut tag, 2), None);

        // Settles via Record::Input.
        tm.apply_event(
            Event::Record {
                seq: 1,
                record: input_record(CLIENT, 2, "again"),
            },
            Some(CLIENT),
            20,
            Some(40),
        );
        assert!(tm.pending().is_none());
    }

    #[test]
    fn answered_deduplicates_question_and_dwell_emits_seen() {
        let mut tm = TrackedMirror::new("s1".into(), WindowLimits::default());
        tm.apply_event(head(1), Some(CLIENT), 0, Some(0));

        tm.apply_event(
            Event::Live(Live::Asked {
                call: "c1".into(),
                why: "rule".into(),
                loads: Vec::new(),
            }),
            Some(CLIENT),
            1,
            None,
        );
        assert_eq!(tm.question(), Some("c1"));
        tm.mark_answered("c1".into());
        assert_eq!(tm.question(), None);

        // Dwell -> Up::Seen.
        assert_eq!(tm.sample_seen(Some(4), 100), None);
        assert_eq!(tm.seen_due(), Some(100 + DWELL_MS));
        assert_eq!(
            tm.sample_seen(Some(4), 100 + DWELL_MS),
            Some(Up::Seen {
                session: "s1".into(),
                seq: 4,
            })
        );
        assert_eq!(tm.seen(), Some(4));
    }

    #[test]
    fn non_joining_head_resets_trimmed_and_window_bytes() {
        let limits = WindowLimits {
            page: 4,
            max_records: Some(10),
            max_bytes: 100,
            max_pages: Some(4),
        };
        let mut tm = TrackedMirror::new("s1".into(), limits);
        tm.apply_event(head(0), Some(CLIENT), 0, Some(0));
        tm.apply_event(
            Event::Record {
                seq: 0,
                record: message_record("r0"),
            },
            Some(CLIENT),
            1,
            Some(60),
        );
        assert!(tm.trim_to_bytes(0));
        assert!(tm.trimmed());
        assert_eq!(tm.window_bytes(), 0);

        // A non-joining Head (e.g. after reconnect with gap) replaces the window
        // and must clear trimmed so the new whole window is not marked partial.
        tm.lose();
        assert_eq!(
            tm.apply_event(head(5), Some(CLIENT), 10, Some(0)),
            EventOutcome::Applied {
                joined: Some(false)
            }
        );
        assert!(!tm.trimmed());
        assert_eq!(tm.window_bytes(), 0);
    }

    #[test]
    fn pending_reconciles_across_non_joining_head_via_page_replay_and_queue() {
        // Case A: non-joining Head advances past pending.at -> needs_reconcile()
        // drives backward read, and Record::Input in the page settles pending.
        let mut tm = TrackedMirror::new("s1".into(), WindowLimits::default());
        tm.apply_event(head(1), Some(CLIENT), 0, Some(0));
        tm.send_prompt(10, 1, "hello".into(), Vec::new(), 1);
        tm.lose();

        tm.apply_event(head(3), Some(CLIENT), 10, Some(0));
        assert!(tm.pending().unwrap().uncertain);
        assert!(tm.needs_reconcile());
        let mut tag = 20;
        assert_eq!(
            tm.replay_pending(&mut tag, 2),
            None,
            "must reconcile before replay"
        );

        let WantStep::Send(Up::Read {
            tag: read_tag,
            before,
            limit,
            ..
        }) = tm.next_request(&mut tag, false)
        else {
            panic!("expected reconciliation read");
        };
        assert_eq!((before, limit), (3, 3));

        assert_eq!(
            tm.apply_page(
                read_tag,
                0,
                vec![
                    message_record("r0"),
                    input_record(CLIENT, 1, "hello"),
                    message_record("r2"),
                ],
                Some(CLIENT),
                Some(120),
            ),
            PageOutcome::Applied { advanced: true }
        );
        assert!(
            tm.pending().is_none(),
            "Record::Input in page settled pending"
        );

        // Case B: reconciliation page reaches pending.at without finding Input ->
        // replay_pending replays once for generation 2.
        let mut tm = TrackedMirror::new("s1".into(), WindowLimits::default());
        tm.apply_event(head(1), Some(CLIENT), 0, Some(0));
        tm.send_prompt(10, 2, "missing".into(), Vec::new(), 1);
        tm.lose();

        tm.apply_event(head(2), Some(CLIENT), 10, Some(0));
        assert!(tm.needs_reconcile());
        let mut tag = 30;
        let WantStep::Send(Up::Read { tag: read_tag, .. }) = tm.next_request(&mut tag, false)
        else {
            panic!("expected read");
        };
        tm.apply_page(
            read_tag,
            0,
            vec![message_record("r0"), message_record("r1")],
            Some(CLIENT),
            Some(80),
        );
        assert!(!tm.needs_reconcile());
        let replayed = tm.replay_pending(&mut tag, 2);
        assert!(matches!(replayed, Some(Up::Prompt { key: 2, .. })));

        // Case C: Head's glance.queue already contains the pending prompt -> settled.
        let mut tm = TrackedMirror::new("s1".into(), WindowLimits::default());
        tm.apply_event(head(1), Some(CLIENT), 0, Some(0));
        tm.send_prompt(10, 3, "queued".into(), Vec::new(), 1);
        tm.lose();

        let mut glance = Glance::default();
        glance.queue.push(Accepted {
            id: 3,
            client: CLIENT.into(),
            key: 3,
            text: "queued".into(),
            own: None,
            files: Vec::new(),
            at_ms: 10,
            origin: InputOrigin::View,
        });
        tm.apply_event(
            Event::Head {
                next: 2,
                glance: Box::new(glance),
                status: None,
                runtime: Runtime::default(),
                catchup: Vec::new(),
            },
            Some(CLIENT),
            20,
            Some(0),
        );
        assert!(
            tm.pending().is_none(),
            "glance.queue on Head settled pending"
        );
    }
}
