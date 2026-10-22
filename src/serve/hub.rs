//! What the connections and the turn share: the events since the server
//! started, and the calls waiting for an answer. One lock and one condition
//! variable: a reader takes what it has not seen and waits for more.
use crate::{
    cancel::{self, Flag},
    clock::Clock,
    error::Result,
    policy::Approval,
    session::{Outcome, Record},
    turn::Event,
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    time::Duration,
};

/// SSE frame bytes kept for a client that reconnects; older frames fall out, so
/// a client that was away a long time reads the rest and misses the first.
const KEEP: usize = 4 * 1024 * 1024;
/// How long a reader waits for the next event before it looks again.
pub const WAIT: Duration = Duration::from_secs(1);
/// How many such waits pass with nothing to say before the stream says it is
/// there, so nothing in between takes it for gone.
pub const PING: usize = 15;
/// How long a call waits for an answer before the turn goes on without it:
/// nobody watching must not hold a turn forever.
pub const ASK: Duration = Duration::from_secs(300);
/// How often a call looks at the turn's flag while it waits.
const POLL: Duration = Duration::from_millis(33);

/// How a turn ended, for the state that started it.
pub struct Finished {
    pub result: Result<Outcome>,
    /// The log length it left: what the user has now seen.
    pub seen: Option<u64>,
}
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
    frames: VecDeque<Frame>,
    /// Bytes of the retained SSE frames, including their framing.
    kept: usize,
    /// The payload offset the last frame ends at: what a client resumes from.
    end: u64,
    /// The log length the newest record a client read ended at: the view
    /// that serves it has seen the log that far.
    delivered: Option<u64>,
    /// The running turn's flag, and how the last one ended.
    flag: Option<Arc<Flag>>,
    finished: Option<Finished>,
    /// The calls waiting for an answer, by the id an answer names.
    waiting: BTreeMap<u64, SyncSender<Approval>>,
    next: u64,
}
/// The shared state. Nothing here reads the session: the log is the turn's.
pub struct Hub {
    state: Mutex<State>,
    ready: Condvar,
    /// The clock a call's wait is measured on, so a test moves it.
    clock: Clock,
}
impl Hub {
    pub fn new(clock: Clock) -> Self {
        Self {
            state: Mutex::new(State::default()),
            ready: Condvar::new(),
            clock,
        }
    }
    /// Append `event` as one frame; every client that has not seen it gets it.
    pub fn push(&self, event: &Event) -> Result<()> {
        self.lock().push(&serde_json::to_vec(event)?, None);
        self.ready.notify_all();
        Ok(())
    }
    /// Append a record another view of the session appended to the log, at
    /// the log length it ends at: a client that reads it has read the log
    /// that far.
    pub fn push_record(&self, record: &Record, log: u64) -> Result<()> {
        let json = serde_json::to_vec(&Event::Record(record.clone()))?;
        self.lock().push(&json, Some(log));
        self.ready.notify_all();
        Ok(())
    }
    /// Push the records a client reads first, as the log keeps them.
    pub fn seed(&self, records: &[Record]) -> Result<()> {
        for record in records {
            self.push(&Event::Record(record.clone()))?;
        }
        Ok(())
    }
    /// The frames after `from`, waiting up to `wait` for one: an empty list
    /// means nothing came.
    pub fn read(&self, from: u64, wait: Duration) -> Vec<(u64, Vec<u8>)> {
        let state = self.lock();
        let state = match (state.frames.iter()).any(|frame| frame.end > from) {
            true => state,
            false => {
                self.ready
                    .wait_timeout(state, wait)
                    .unwrap_or_else(|error| error.into_inner())
                    .0
            }
        };
        (state.frames.iter())
            .filter(|frame| frame.end > from)
            .map(|frame| (frame.end, frame.bytes.clone()))
            .collect()
    }
    /// Everything up to `end` went to a client: the log length the newest
    /// record among those frames ends at is what that client has seen.
    pub fn sent(&self, end: u64) {
        let mut state = self.lock();
        let delivered = (state.frames.iter())
            .filter(|frame| frame.end <= end)
            .filter_map(|frame| frame.log)
            .max();
        if let Some(delivered) = delivered {
            state.delivered = Some(state.delivered.unwrap_or(0).max(delivered));
        }
    }
    /// The log length the newest record a client read ended at: what the
    /// view that serves it has seen. `None` until a client reads one.
    pub fn delivered(&self) -> Option<u64> {
        self.lock().delivered
    }
    /// Show the call `event` makes and wait for its answer, up to `timeout`.
    /// Past it, and when the turn is cancelled, the call is not run: nobody
    /// watching must not hold a turn forever.
    pub fn ask(
        &self,
        event: impl FnOnce(u64) -> Event,
        timeout: Duration,
        flag: &Flag,
    ) -> Result<Approval> {
        cancel::check(flag)?;
        let (id, receiver) = {
            let mut state = self.lock();
            let id = state.next;
            state.next += 1;
            let (reply, receiver) = mpsc::sync_channel(1);
            state.waiting.insert(id, reply);
            (id, receiver)
        };
        let result = (|| {
            self.push(&event(id))?;
            let deadline = self.clock.now() + timeout;
            loop {
                cancel::check(flag)?;
                match receiver.recv_timeout(POLL) {
                    Ok(choice) => return Ok(choice),
                    Err(RecvTimeoutError::Timeout) if self.clock.now() >= deadline => {
                        return Ok(Approval::Cancelled);
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    // The sender is gone: no answer can come.
                    Err(RecvTimeoutError::Disconnected) => return Ok(Approval::Cancelled),
                }
            }
        })();
        self.lock().waiting.remove(&id);
        result
    }
    /// Answer the call `id` waits on; false when nothing waits on it.
    pub fn answer(&self, id: u64, choice: Approval) -> bool {
        let Some(reply) = self.lock().waiting.remove(&id) else {
            return false;
        };
        reply.try_send(choice).is_ok()
    }
    /// A turn began, with the flag that cancels it.
    pub fn start(&self, flag: Arc<Flag>) {
        self.lock().flag = Some(flag);
    }
    /// Cancel the turn that runs, if one does.
    pub fn cancel(&self) -> bool {
        let state = self.lock();
        match &state.flag {
            Some(flag) => {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                true
            }
            None => false,
        }
    }
    /// The turn ended: the state that started it reads this next.
    pub fn finish(&self, finished: Finished, done: Option<&[u8]>) {
        let mut state = self.lock();
        state.flag = None;
        state.finished = Some(finished);
        if let Some(done) = done {
            state.push(done, None);
        }
        drop(state);
        self.ready.notify_all();
    }
    /// How the last turn ended, once.
    pub fn take_finished(&self) -> Option<Finished> {
        self.lock().finished.take()
    }
    /// Forget every frame: another session's log is what the next client
    /// reads. The offsets go on, so a client that reconnects reads the new
    /// ones and never an old one twice.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.frames.clear();
        state.kept = 0;
        // What a client read was the log left behind.
        state.delivered = None;
        // The turn that ended belongs to the session left behind.
        state.finished = None;
        // A call of the session left behind is never answered now.
        state.waiting.clear();
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
}
impl State {
    /// One frame: its payload, the offset it ends at, the log length it
    /// accounts for, and its trimming.
    fn push(&mut self, json: &[u8], log: Option<u64>) {
        self.end += json.len() as u64;
        let mut bytes = format!("id: {}\ndata: ", self.end).into_bytes();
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn retained_bytes_include_framing_at_the_exact_limit() {
        let mut state = State::default();
        // Seven offset digits plus "id: ", "\ndata: " and "\n\n".
        let payload = vec![b'x'; KEEP - 20];
        state.push(&payload, None);
        assert_eq!(state.kept, KEEP);
        assert_eq!(state.frames.len(), 1);
        assert_eq!(state.kept, state.frames[0].bytes.len());
        state.push(b"{}", None);
        assert_eq!(state.frames.len(), 1);
        assert_eq!(state.kept, state.frames[0].bytes.len());
        assert_eq!(state.kept, 22);
    }

    #[test]
    fn eviction_keeps_one_oversized_frame_and_accounts_for_every_removal() {
        let mut state = State::default();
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
        let hub = Hub::new(Clock::test(None));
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

    #[test]
    fn a_cancelled_approval_leaves_no_waiter() {
        let hub = Hub::new(Clock::test(None));
        let flag = Flag::new(false);
        let result = hub.ask(
            |_| {
                flag.store(true, Ordering::Relaxed);
                Event::Note {
                    content: "cancelled".into(),
                }
            },
            ASK,
            &flag,
        );
        assert_eq!(result.unwrap_err().name(), "Cancelled");
        assert!(hub.lock().waiting.is_empty());
        assert!(!hub.answer(0, Approval::AllowOnce));
    }
}
