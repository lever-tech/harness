//! Bounded SSE replay for browser connections. Execution and approvals
//! belong to the common control owner, not this transport buffer.
use crate::{
    error::{Error, Result},
    file,
    session::Record,
    turn::Event,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

/// SSE replay bytes. A gap is replaced by Reset and the authoritative bounded
/// record tail, control identity, recoverable inputs and pending questions,
/// never a partial replay.
const KEEP: usize = 4 * 1024 * 1024;
/// How long a reader waits for the next event before it looks again.
pub const WAIT: Duration = Duration::from_secs(1);
/// How many such waits pass with nothing to say before the stream says it is
/// there, so nothing in between takes it for gone.
pub const PING: usize = 15;
/// One event, as the stream sends it: the payload, the offset it ends at,
/// and, for a record another view of the session appended, the log length
/// that record ends at.
struct Frame {
    end: u64,
    bytes: Vec<u8>,
    log: Option<u64>,
}
#[derive(Default)]
struct State {
    generation: String,
    frames: VecDeque<Frame>,
    /// Bytes of the retained SSE frames, including their framing.
    kept: usize,
    /// The payload offset the last frame ends at: what a client resumes from.
    end: u64,
    /// The log length the newest record a client read ended at: the view
    /// that serves it has seen the log that far.
    delivered: Option<u64>,
    /// Successfully written SSE offset, distinct from a durable log cutoff.
    delivered_frame: u64,
    subscribers: usize,
    /// Last evicted/cleared offset. Earlier cursors require a snapshot.
    floor: u64,
    /// Same bounded tail as session replay: complete records, at most 64
    /// messages, within the session's 64 MiB/16,384-record bounds. Transient
    /// deltas are deliberately not part of an authoritative snapshot.
    records: VecDeque<(bool, Vec<u8>)>,
    shown: usize,
    skipped: usize,
    log: Option<u64>,
    control: Option<Vec<u8>>,
    /// Latest refusal before a Done could be recorded. Kept separately from
    /// history so a gap can still report it; the next run replaces it.
    completion: Option<Vec<u8>>,
    returned: BTreeMap<u64, Vec<u8>>,
    pending: BTreeMap<u64, Vec<u8>>,
}
/// The shared state. Nothing here reads the session: the log is the turn's.
pub struct Hub {
    state: Mutex<State>,
    ready: Condvar,
}
/// One actual SSE lifetime, not a cache/request Arc reference count.
pub struct Subscription(Arc<Hub>);
impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.lock().subscribers -= 1;
    }
}
impl Hub {
    pub fn new() -> Result<Self> {
        Ok(Self {
            state: Mutex::new(State {
                generation: file::random()?,
                ..State::default()
            }),
            ready: Condvar::new(),
        })
    }
    pub fn subscribe(self: &Arc<Self>) -> Subscription {
        self.lock().subscribers += 1;
        Subscription(self.clone())
    }
    pub fn subscribed(&self) -> bool {
        self.lock().subscribers > 0
    }
    /// Newest record boundary published before the next Control event.
    pub fn log(&self) -> u64 {
        self.lock().log.unwrap_or(0)
    }
    pub fn delivered_frame(&self) -> u64 {
        self.lock().delivered_frame
    }
    /// Full recoverable input; its exact frame offset gates explicit ACK.
    pub fn recover(&self, incarnation: &str, sequence: u64, text: &str) -> Result<u64> {
        let event = Event::Returned {
            incarnation: incarnation.into(),
            sequence,
            text: text.into(),
        };
        let json = serde_json::to_vec(&event)?;
        let mut state = self.lock();
        state.remember(&event, &json, None);
        state.push(&json, None);
        self.ready.notify_all();
        Ok(state.end)
    }
    pub fn acknowledged(&self, through: u64) {
        self.lock()
            .returned
            .retain(|sequence, _| *sequence > through);
    }
    /// A replay offset belongs to this HTTP hub, not merely its runtime.
    /// Restarting serve loses replay even if the shared runtime survives.
    /// Zero opens a fresh view; every other cursor must carry a generation.
    pub fn cursor(&self, value: &str) -> Result<u64> {
        if value == "0" {
            return Ok(0);
        }
        let (generation, offset) = value.split_once(':').ok_or(Error::new("InvalidArgument"))?;
        if generation.len() != 43
            || !generation
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || offset.is_empty()
            || !offset.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(Error::new("InvalidArgument"));
        }
        let offset = offset
            .parse::<u64>()
            .map_err(|_| Error::new("InvalidArgument"))?;
        Ok(if generation == self.lock().generation {
            offset
        } else {
            u64::MAX
        })
    }
    /// Append `event` as one frame; every client that has not seen it gets it.
    pub fn push(&self, event: &Event) -> Result<()> {
        let json = serde_json::to_vec(event)?;
        let mut state = self.lock();
        if matches!(event, Event::Control { .. })
            && state.control.as_deref() == Some(json.as_slice())
        {
            return Ok(());
        }
        state.remember(event, &json, None);
        state.push(&json, None);
        self.ready.notify_all();
        Ok(())
    }
    /// Report an unrecorded completion without inventing durable history.
    /// Keep just the latest one across replay gaps, until another run starts.
    pub fn finish(&self, done: &Record) -> Result<()> {
        let json = serde_json::to_vec(&Event::Record(done.clone()))?;
        let mut state = self.lock();
        state.completion = Some(json.clone());
        state.push(&json, None);
        self.ready.notify_all();
        Ok(())
    }
    /// Append a record another view of the session appended to the log, at
    /// the log length it ends at: a client that reads it has read the log
    /// that far.
    pub fn push_record(&self, record: &Record, log: u64) -> Result<()> {
        let event = Event::Record(record.clone());
        let json = serde_json::to_vec(&event)?;
        let mut state = self.lock();
        state.remember(&event, &json, Some(log));
        state.push(&json, Some(log));
        self.ready.notify_all();
        Ok(())
    }
    /// Push the records a client reads first, as the log keeps them.
    pub fn seed(&self, records: &[Record], skipped: usize, log: u64) -> Result<()> {
        for record in records {
            self.push(&Event::Record(record.clone()))?;
        }
        let mut state = self.lock();
        state.skipped += skipped;
        state.log = Some(log);
        if let Some(last) = state.frames.back_mut() {
            last.log = Some(log);
        }
        Ok(())
    }
    /// The frames after `from`, waiting up to `wait` for one: an empty list
    /// means nothing came.
    pub fn read(&self, from: u64, wait: Duration) -> Vec<(u64, Vec<u8>)> {
        let state = self.lock();
        if from < state.floor || from > state.end {
            return state.snapshot(from);
        }
        let state = match (state.frames.iter()).any(|frame| frame.end > from) {
            true => state,
            false => {
                self.ready
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|error| error.into_inner())
                    .0
            }
        };
        if from < state.floor || from > state.end {
            return state.snapshot(from);
        }
        (state.frames.iter())
            .filter(|frame| frame.end > from)
            .map(|frame| (frame.end, frame.bytes.clone()))
            .collect()
    }
    /// Everything up to `end` went to a client: the log length the newest
    /// record among those frames ends at is what that client has seen.
    pub fn sent(&self, end: u64) {
        let mut state = self.lock();
        state.delivered_frame = state.delivered_frame.max(end);
        let delivered = (state.frames.iter())
            .filter(|frame| frame.end <= end)
            .filter_map(|frame| frame.log)
            .max();
        let delivered = delivered.or_else(|| (end == state.end).then_some(state.log).flatten());
        if let Some(delivered) = delivered {
            state.delivered = Some(state.delivered.unwrap_or(0).max(delivered));
        }
    }
    /// The log length the newest record a client read ended at: what the
    /// view that serves it has seen. `None` until a client reads one.
    pub fn delivered(&self) -> Option<u64> {
        self.lock().delivered
    }
    /// Forget every frame: another session's log is what the next client
    /// reads. The offsets go on, so a client that reconnects reads the new
    /// ones and never an old one twice.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.frames.clear();
        state.kept = 0;
        state.floor = state.end;
        state.records.clear();
        state.shown = 0;
        state.skipped = 0;
        state.log = None;
        state.control = None;
        state.completion = None;
        state.returned.clear();
        state.pending.clear();
        // What a client read was the log left behind.
        state.delivered = None;
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}
impl State {
    fn remember(&mut self, event: &Event, json: &[u8], log: Option<u64>) {
        match event {
            Event::Record(record) => {
                if matches!(record, Record::Started { .. } | Record::Done { .. }) {
                    self.completion = None;
                }
                let message = matches!(record, Record::Message { .. });
                self.records.push_back((message, json.to_vec()));
                self.shown += message as usize;
                while self.shown > crate::session::REPLAY_LIMIT {
                    if self.records.pop_front().is_some_and(|(message, _)| message) {
                        self.shown -= 1;
                        self.skipped += 1;
                    }
                }
                self.log = log.or(self.log);
            }
            Event::Control { run, .. } => {
                self.control = Some(json.to_vec());
                if run.is_some() {
                    self.completion = None;
                }
            }
            Event::Returned { sequence, .. } => {
                self.returned.insert(*sequence, json.to_vec());
            }
            Event::Approval { id, .. } => {
                self.pending.insert(*id, json.to_vec());
            }
            Event::Resolved { id } => {
                self.pending.remove(id);
            }
            _ => {}
        }
    }
    /// Snapshot frames have no resumable id until the last frame. A broken
    /// snapshot therefore reconnects at the old gap and starts with Reset
    /// again, instead of silently losing its remaining records/questions.
    fn snapshot(&self, from: u64) -> Vec<(u64, Vec<u8>)> {
        let mut json = vec![serde_json::to_vec(&Event::Reset).expect("serializable reset")];
        if self.skipped > 0 {
            json.push(
                serde_json::to_vec(&Event::Note {
                    content: format!("{} earlier messages are not shown", self.skipped),
                })
                .expect("serializable note"),
            );
        }
        json.extend(self.records.iter().map(|(_, bytes)| bytes.clone()));
        json.extend(self.completion.iter().cloned());
        json.extend(self.returned.values().cloned());
        json.extend(self.pending.values().cloned());
        if let Some(control) = &self.control {
            json.push(control.clone());
        }
        let last = json.len() - 1;
        json.into_iter()
            .enumerate()
            .map(|(index, json)| {
                let (end, mut bytes) = if index == last {
                    (self.end, self.head(self.end))
                } else {
                    (from, b"data: ".to_vec())
                };
                bytes.extend(json);
                bytes.extend_from_slice(b"\n\n");
                (end, bytes)
            })
            .collect()
    }
    fn head(&self, end: u64) -> Vec<u8> {
        format!("id: {}:{end}\ndata: ", self.generation).into_bytes()
    }
    /// One frame: its payload, the offset it ends at, the log length it
    /// accounts for, and its trimming.
    fn push(&mut self, json: &[u8], log: Option<u64>) {
        self.end += json.len() as u64;
        let mut bytes = self.head(self.end);
        bytes.extend_from_slice(json);
        bytes.extend_from_slice(b"\n\n");
        self.kept += bytes.len();
        self.frames.push_back(Frame {
            end: self.end,
            bytes,
            log,
        });
        while self.kept > KEEP && self.frames.len() > 1 {
            let gone = self.frames.pop_front().expect("one frame");
            self.kept -= gone.bytes.len();
            self.floor = gone.end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(frames: &[(u64, Vec<u8>)]) -> Vec<serde_json::Value> {
        frames
            .iter()
            .map(|(_, frame)| {
                let text = std::str::from_utf8(frame).unwrap();
                let data = text
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
                    .unwrap();
                serde_json::from_str(data).unwrap()
            })
            .collect()
    }
    fn message(role: crate::conversation::Role, text: &str) -> Record {
        Record::Message {
            message: crate::conversation::Message::text(role, text.into()),
        }
    }
    fn approval(id: u64) -> Event {
        Event::Approval {
            incarnation: "runtime-one".into(),
            run: 7,
            id,
            tool_call_id: format!("call-{id}"),
            call: format!("echo {id}"),
            why: "the rule asks".into(),
            child: None,
        }
    }

    #[test]
    fn a_gap_resets_and_snapshots_complete_records_control_and_pending_approvals() {
        let hub = Hub::new().unwrap();
        hub.push_record(&message(crate::conversation::Role::User, "prompt"), 10)
            .unwrap();
        hub.push(&Event::Text {
            content: "draft".into(),
        })
        .unwrap();
        hub.push_record(
            &message(crate::conversation::Role::Assistant, "final reply"),
            20,
        )
        .unwrap();
        hub.push(&approval(1)).unwrap();
        hub.push(&approval(2)).unwrap();
        hub.push(&Event::Resolved { id: 1 }).unwrap();
        hub.push(&Event::Control {
            incarnation: "runtime-one".into(),
            run: Some(7),
            seen: 20,
        })
        .unwrap();
        // Force all prior transport frames out, not the authoritative tail.
        hub.push(&Event::Note {
            content: "x".repeat(KEEP),
        })
        .unwrap();
        hub.push(&Event::Note {
            content: "last transient".into(),
        })
        .unwrap();
        let floor = hub.lock().floor;
        let frames = hub.read(0, Duration::ZERO);
        let events = decoded(&frames);
        assert_eq!(events[0]["type"], "reset");
        assert_eq!(
            events
                .iter()
                .filter(|event| event["type"] == "message")
                .count(),
            2
        );
        assert_eq!(events[2]["message"]["content"], "final reply");
        assert!(!events.iter().any(|event| event["type"] == "text"));
        let questions: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "approval")
            .collect();
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0]["id"], 2);
        assert_eq!(questions[0]["run"], 7);
        assert_eq!(questions[0]["incarnation"], "runtime-one");
        assert_eq!(events.last().unwrap()["type"], "control");
        for (end, bytes) in &frames[..frames.len() - 1] {
            assert_eq!(*end, 0, "an incomplete snapshot cannot advance the cursor");
            assert!(!bytes.starts_with(b"id:"));
        }
        // Interrupted snapshots start with Reset again. A completed one
        // resumes after all of its records, never repeating a final reply.
        assert_eq!(decoded(&hub.read(0, Duration::ZERO))[0]["type"], "reset");
        let end = frames.last().unwrap().0;
        hub.sent(end);
        assert_eq!(hub.delivered(), Some(20));
        assert!(hub.read(end, Duration::ZERO).is_empty());
        assert_eq!(decoded(&hub.read(floor, Duration::ZERO))[0]["type"], "note");
    }

    #[test]
    fn snapshots_bound_history_at_whole_messages_and_report_omissions() {
        let hub = Hub::new().unwrap();
        for index in 0..crate::session::REPLAY_LIMIT + 5 {
            hub.push_record(
                &message(crate::conversation::Role::User, &index.to_string()),
                index as u64 + 1,
            )
            .unwrap();
        }
        let end = hub.lock().end;
        // A cursor from an earlier server incarnation is a gap, not an
        // instruction to wait forever for this hub to reach that offset.
        let events = decoded(&hub.read(end + 1, Duration::ZERO));
        assert_eq!(events[0]["type"], "reset");
        assert_eq!(events[1]["content"], "5 earlier messages are not shown");
        let messages: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "message")
            .collect();
        assert_eq!(messages.len(), crate::session::REPLAY_LIMIT);
        assert_eq!(messages[0]["message"]["content"], "5");
        assert_eq!(
            messages.last().unwrap()["message"]["content"],
            (crate::session::REPLAY_LIMIT + 4).to_string()
        );
    }

    #[test]
    fn clearing_snapshot_state_cannot_replay_an_old_sessions_approvals() {
        let hub = Hub::new().unwrap();
        hub.push(&approval(1)).unwrap();
        let old = hub.lock().end;
        hub.clear();
        hub.push(&Event::Reset).unwrap();
        hub.push(&Event::Control {
            incarnation: "runtime-two".into(),
            run: None,
            seen: 0,
        })
        .unwrap();
        let events = decoded(&hub.read(0, Duration::ZERO));
        assert_eq!(events[0]["type"], "reset");
        assert!(!events.iter().any(|event| event["type"] == "approval"));
        assert_eq!(events.last().unwrap()["incarnation"], "runtime-two");
        let resumed = decoded(&hub.read(old, Duration::ZERO));
        assert_eq!(resumed[0]["type"], "reset");
    }

    #[test]
    fn authoritative_snapshots_can_exceed_transport_replay_without_truncating_records() {
        let hub = Hub::new().unwrap();
        let content = "x".repeat(crate::conversation::TEXT_LIMIT);
        for index in 1..=5 {
            hub.push_record(
                &message(crate::conversation::Role::Assistant, &content),
                index,
            )
            .unwrap();
        }
        assert!(hub.lock().kept <= KEEP);
        let frames = hub.read(0, Duration::ZERO);
        assert!(frames.iter().map(|(_, bytes)| bytes.len()).sum::<usize>() > KEEP);
        let events = decoded(&frames);
        assert_eq!(events[0]["type"], "reset");
        let messages: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "message")
            .collect();
        assert_eq!(messages.len(), 5);
        assert!(
            messages
                .iter()
                .all(|event| event["message"]["content"] == content)
        );
        hub.sent(frames.last().unwrap().0);
        assert_eq!(hub.delivered(), Some(5));
    }

    #[test]
    fn a_seeded_snapshot_advances_delivery_only_after_its_complete_log_boundary() {
        let hub = Hub::new().unwrap();
        hub.seed(&[message(crate::conversation::Role::User, "kept")], 3, 123)
            .unwrap();
        assert_eq!(hub.delivered(), None);
        let end = hub.lock().end;
        let frames = hub.read(end + 1, Duration::ZERO);
        let events = decoded(&frames);
        assert_eq!(events[0]["type"], "reset");
        assert_eq!(events[1]["content"], "3 earlier messages are not shown");
        hub.sent(frames.last().unwrap().0);
        assert_eq!(hub.delivered(), Some(123));
    }

    #[test]
    fn an_unrecorded_refusal_survives_a_gap_without_becoming_durable_history() {
        let hub = Hub::new().unwrap();
        hub.push_record(&message(crate::conversation::Role::User, "unseen"), 123)
            .unwrap();
        hub.finish(&Record::done(&Err(Error::new("SessionChanged")), 0))
            .unwrap();
        hub.push(&Event::Control {
            incarnation: "runtime".into(),
            run: None,
            seen: 123,
        })
        .unwrap();
        let end = hub.lock().end;
        let events = decoded(&hub.read(end + 1, Duration::ZERO));
        assert_eq!(events[0]["type"], "reset");
        assert_eq!(events[1]["message"]["content"], "unseen");
        assert_eq!(events[2]["error"], "SessionChanged");
        assert_eq!(events[3]["seen"], 123);
        assert_eq!(hub.lock().records.len(), 1);
        // The next run replaces the refusal even before Started is durable.
        hub.push(&Event::Control {
            incarnation: "runtime".into(),
            run: Some(2),
            seen: 123,
        })
        .unwrap();
        let events = decoded(&hub.read(u64::MAX, Duration::ZERO));
        assert!(!events.iter().any(|event| event["type"] == "done"));
        assert_eq!(events.last().unwrap()["run"], 2);
        hub.finish(&Record::done(&Err(Error::new("AnotherRefusal")), 0))
            .unwrap();
        hub.clear();
        assert!(hub.lock().completion.is_none());
    }

    #[test]
    fn subscribers_follow_actual_sse_lifetimes_not_hub_owners_or_resets() {
        let hub = Arc::new(Hub::new().unwrap());
        let cached = hub.clone();
        assert!(!hub.subscribed());
        let first = hub.subscribe();
        let second = hub.subscribe();
        assert!(hub.subscribed());
        hub.clear();
        drop(first);
        assert!(hub.subscribed());
        drop(second);
        assert!(!cached.subscribed());
    }

    #[test]
    fn full_returned_inputs_survive_replay_gaps_until_explicit_acknowledgement() {
        let hub = Hub::new().unwrap();
        let text = "first line\nsecond line\nlast line";
        let end = hub.recover("runtime", 1, text).unwrap();
        assert_eq!(hub.delivered_frame(), 0);
        let snapshot = hub.read(u64::MAX, Duration::ZERO);
        let events = decoded(&snapshot);
        assert_eq!(events[1]["type"], "returned");
        assert_eq!(events[1]["text"], text);
        // Merely reading/serializing a frame is not delivery or ACK.
        assert_eq!(hub.lock().returned.len(), 1);
        assert_eq!(hub.delivered_frame(), 0);
        hub.sent(end);
        assert_eq!(hub.delivered_frame(), end);
        assert_eq!(hub.lock().returned.len(), 1);
        hub.acknowledged(1);
        assert!(hub.lock().returned.is_empty());
        assert!(
            !decoded(&hub.read(u64::MAX, Duration::ZERO))
                .iter()
                .any(|event| event["type"] == "returned")
        );
    }

    #[test]
    fn replay_cursors_are_bound_to_the_http_hub_generation() {
        let old = Hub::new().unwrap();
        let hub = Hub::new().unwrap();
        hub.push(&Event::Control {
            incarnation: "runtime".into(),
            run: None,
            seen: 0,
        })
        .unwrap();
        let end = hub.lock().end;
        let current = format!("{}:{end}", hub.lock().generation);
        assert_eq!(hub.cursor(&current).unwrap(), end);
        assert_eq!(hub.cursor("0").unwrap(), 0);
        // Even an offset that exists in this new buffer is stale when its
        // HTTP server generation differs; the runtime may be unchanged.
        let stale = format!("{}:{end}", old.lock().generation);
        let from = hub.cursor(&stale).unwrap();
        assert_eq!(decoded(&hub.read(from, Duration::ZERO))[0]["type"], "reset");
        for malformed in ["12", "bad:12", "0:0", "", "::"] {
            assert!(hub.cursor(malformed).is_err(), "{malformed}");
        }
    }

    #[test]
    fn retained_bytes_include_framing_at_the_exact_limit() {
        let mut state = State {
            generation: "g".repeat(43),
            ..State::default()
        };
        // Generation + colon (44), seven offset digits and SSE framing (20).
        let payload = vec![b'x'; KEEP - 64];
        state.push(&payload, None);
        assert_eq!(state.kept, KEEP);
        assert_eq!(state.frames.len(), 1);
        assert_eq!(state.kept, state.frames[0].bytes.len());
        state.push(b"{}", None);
        assert_eq!(state.frames.len(), 1);
        assert_eq!(state.kept, state.frames[0].bytes.len());
        assert_eq!(state.kept, 66);
    }

    #[test]
    fn eviction_keeps_one_oversized_frame_and_accounts_for_every_removal() {
        let mut state = State {
            generation: "g".repeat(43),
            ..State::default()
        };
        for _ in 0..3 {
            state.push(b"{}", None);
        }
        state.push(&vec![b'x'; KEEP + 1], None);
        assert_eq!(state.frames.len(), 1);
        assert!(state.kept > KEEP);
        assert_eq!(state.kept, state.frames[0].bytes.len());
        state.push(b"{}", None);
        assert_eq!(state.frames.len(), 1);
        assert_eq!(state.kept, state.frames[0].bytes.len());
        assert!(state.kept < KEEP);
    }

    #[test]
    fn clearing_frames_resets_retained_bytes_but_not_offsets() {
        let hub = Hub::new().unwrap();
        hub.push(&Event::Note {
            content: "before".into(),
        })
        .unwrap();
        let before = hub.lock().end;
        assert!(hub.lock().kept > 0);
        hub.clear();
        assert_eq!(hub.lock().kept, 0);
        assert!(hub.lock().frames.is_empty());
        assert_eq!(hub.lock().end, before);
        hub.push(&Event::Note {
            content: "after".into(),
        })
        .unwrap();
        let state = hub.lock();
        assert_eq!(state.frames.len(), 1);
        assert_eq!(state.kept, state.frames[0].bytes.len());
        assert!(state.end > before);
    }
}
