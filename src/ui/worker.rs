//! A terminal view of the private shared-session authority. Dropping this
//! adapter detaches the view; only an explicit stop cancels accepted work.
use super::input::{Input, Keys};
#[cfg(test)]
use super::{input::Code, state::State};
use crate::{
    runtime,
    turn::{Event, Task},
};
use lh_core::authority::Question;
use lh_core::error::{Error, Result};
use lh_core::policy::Approval;
use lh_core::usage::UsageTotal;
use lh_front::state::Child;
use lh_host::client::{Admit, Client, Stop};
use lh_host::session::follow::{Follower, Item};
use lh_host::{
    cancel::Flag,
    clock::{Clock, Wake},
    config::Config,
    session,
};
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// The bytes of session text one batch of messages carries, about: the
/// reader sends a batch at this size or at the end of a round, whichever
/// comes first, and the channel holds `BATCHES` of them.
const BATCH_BYTES: usize = 256 * 1024;
const BATCHES: usize = 8;

pub(super) enum Message {
    Event(Seen),
    Approval(Question),
    Resolved(u64, u64),
    Resync,
    Returned(Vec<runtime::Returned>),
    Pending(Vec<runtime::Receipt>, u64),
    Observed(Option<u64>, u64),
    Finished(runtime::Failure),
    /// The children's spending, and one row per child, read off the UI
    /// thread.
    Spending(UsageTotal, Vec<Child>),
    Warming(lh_core::warming::Status),
    /// Whether the session's log is faulted, when that changes.
    LogFailed(bool),
    Failed(Error),
    /// The runtime stopped answering: the view reconnects.
    Lost(Error),
}
pub(super) struct Worker {
    pub(super) started: Instant,
    pub(super) receiver: Option<Receiver<Vec<Message>>>,
    /// The messages of a batch not taken yet.
    inbox: VecDeque<Message>,
    client: Arc<Mutex<Client>>,
    running: Arc<AtomicU64>,
    observed: Option<u64>,
    admitted: Arc<AtomicU64>,
    queued: BTreeMap<u64, (runtime::Receipt, String)>,
    cancelled: Flag,
    seen: Arc<AtomicU64>,
    stop_reader: Arc<Flag>,
    thread: Option<JoinHandle<()>>,
    clock: Clock,
    /// The last ticket a finished round of the reader began after: each
    /// round posts all it found before it counts. A test asks for a ticket
    /// and waits for a round that began after it, not for time to pass.
    #[cfg(test)]
    rounds: Arc<AtomicU64>,
    /// The tickets tests asked for; a new one makes the reader ask the
    /// runtime again at once.
    #[cfg(test)]
    asked: Arc<AtomicU64>,
    /// The watch answers the reader took: an idle view takes none.
    #[cfg(test)]
    watched: Arc<AtomicU64>,
}
impl Worker {
    /// A view of the session at `path`. Its reader waits on the runtime's
    /// watch, reads what changed and pokes `wake` once it has posted it.
    pub(super) fn connect(
        cfg: &Config,
        path: &Path,
        sessions: &Path,
        seen: Option<u64>,
        name: Option<&str>,
        clock: Clock,
        wake: Arc<Wake>,
    ) -> Result<Self> {
        let client = Client::open(
            cfg,
            path,
            sessions,
            name,
            clock.clone(),
            crate::runtime::START,
        )?;
        let initial_run = client.current_run().unwrap_or(0);
        let incarnation = client.incarnation.clone();
        let watcher = client.clone();
        let client = Arc::new(Mutex::new(client));
        let running = Arc::new(AtomicU64::new(initial_run));
        let admitted = Arc::new(AtomicU64::new(0));
        let admission = Arc::clone(&admitted);
        let seen = Arc::new(AtomicU64::new(seen.unwrap_or(0)));
        let stop_reader = Arc::new(Flag::new(false));
        let (channel, receiver) = mpsc::sync_channel(BATCHES);
        let stop = Arc::clone(&stop_reader);
        let (session_path, sessions) = (path.to_owned(), sessions.to_owned());
        let start = seen.load(Ordering::Relaxed);
        #[cfg(test)]
        let (rounds, asked, watched) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        #[cfg(test)]
        let (finished, wanted, answers) = (
            Arc::clone(&rounds),
            Arc::clone(&asked),
            Arc::clone(&watched),
        );
        let thread = thread::Builder::new()
            .name("session-view".into())
            .spawn(move || {
                let mut outbox = Outbox::new(channel, wake);
                // The foreground has already replayed what it shows; this
                // reader follows on from there.
                let mut files = Files::new(&session_path, &sessions, start);
                let mut since = 0;
                while !stop.load(Ordering::Relaxed) {
                    #[cfg(test)]
                    let ticket = wanted.load(Ordering::SeqCst);
                    // Admission and observed busy state change together. A
                    // status names the admissions it predates, so the
                    // foreground never applies it over a newer submit.
                    let before = admission.load(Ordering::Relaxed);
                    let watch = watcher.watch(since, true);
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let (version, status) = match watch {
                        Ok(watched) => watched,
                        Err(error) => {
                            outbox.post(Message::Lost(error));
                            let _ = outbox.send();
                            break;
                        }
                    };
                    #[cfg(test)]
                    answers.fetch_add(1, Ordering::SeqCst);
                    // An admission made meanwhile may be newer than this
                    // status: the next watch answers at once.
                    since = match admission.load(Ordering::Relaxed) == before {
                        true => version,
                        false => 0,
                    };
                    #[cfg(test)]
                    if wanted.load(Ordering::SeqCst) != ticket {
                        since = 0;
                    }
                    // The children's spending changes with the session: each
                    // of their changes reaches this view's watch too.
                    let read = files
                        .read(&mut outbox, &incarnation, status, before, &stop)
                        .and_then(|()| outbox.send());
                    if let Err(error) = read {
                        outbox.post(Message::Failed(error));
                        let _ = outbox.send();
                        break;
                    }
                    #[cfg(test)]
                    finished.store(ticket, Ordering::SeqCst);
                    outbox.wake.poke();
                }
                outbox.wake.poke();
            })?;
        Ok(Self {
            started: clock.now(),
            receiver: Some(receiver),
            inbox: VecDeque::new(),
            client,
            running,
            observed: (initial_run != 0).then_some(initial_run),
            admitted,
            queued: BTreeMap::new(),
            cancelled: Flag::new(false),
            seen,
            stop_reader,
            thread: Some(thread),
            clock,
            #[cfg(test)]
            rounds,
            #[cfg(test)]
            asked,
            #[cfg(test)]
            watched,
        })
    }
    pub(super) fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed) != 0
    }
    /// The run this view knows is live, as the authority last said and as a
    /// turn's own end report corrects it.
    pub(super) fn live(&self) -> Option<u64> {
        Some(self.running.load(Ordering::Relaxed)).filter(|run| *run != 0)
    }
    pub(super) fn run(&self) -> Option<u64> {
        self.observed
    }
    /// Applied by the foreground, never by the polling thread. `through` is
    /// the admission the poll predates, so a poll older than our own accepted
    /// action cannot erase that action's target or hide that it runs.
    pub(super) fn observe(&mut self, run: Option<u64>, through: u64) {
        if through >= self.admitted.load(Ordering::Relaxed) {
            if self.observed != run {
                self.cancelled.store(false, Ordering::Relaxed);
            }
            self.observed = run;
            self.running.store(run.unwrap_or(0), Ordering::Relaxed);
        }
    }
    /// This run is over, whatever a poll that predates our own admission
    /// said. The next poll names what runs now, if anything.
    pub(super) fn finished(&mut self, run: u64) {
        if self.observed == Some(run) {
            self.observed = None;
        }
        if self.running.load(Ordering::Relaxed) == run {
            self.running.store(0, Ordering::Relaxed);
        }
    }
    /// The count [`rounds`](Self::rounds) reaches once a round that began
    /// after this call has posted all it found. The watch it waits on is
    /// answered at once.
    #[cfg(test)]
    pub(super) fn fresh(&self) -> u64 {
        let ticket = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.client.lock().unwrap_or_else(|e| e.into_inner()).wake();
        ticket
    }
    /// Tell every view of the session about a change this one made itself.
    /// A runtime that cannot be asked is noticed by the reader.
    pub(super) fn wake(&self) {
        let _ = self.client.lock().unwrap_or_else(|e| e.into_inner()).wake();
    }
    /// The last ticket a finished round began after.
    #[cfg(test)]
    pub(super) fn rounds(&self) -> u64 {
        self.rounds.load(Ordering::SeqCst)
    }
    /// The watch answers the reader took.
    #[cfg(test)]
    pub(super) fn watched(&self) -> u64 {
        self.watched.load(Ordering::SeqCst)
    }
    pub(super) fn seen(&self) -> u64 {
        self.seen.load(Ordering::Relaxed)
    }
    pub(super) fn rendered(&self, end: Option<u64>) {
        if let Some(end) = end {
            self.seen.fetch_max(end, Ordering::Relaxed);
        }
    }
    pub(super) fn submit(&mut self, cfg: &Config, text: &str, seen: Option<u64>) -> Result<bool> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        client.configure(cfg)?;
        let receipt = client
            .admit(Admit {
                task: Task::Prompt(text.into()),
                seen,
                expected: self.observed,
                scripted: false,
                name: None,
            })?
            .receipt;
        self.admitted.store(receipt.id, Ordering::Relaxed);
        if receipt.queued {
            self.queued
                .insert(receipt.id, (receipt.clone(), text.into()));
        }
        self.observed = Some(receipt.run);
        self.running.store(receipt.run, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
        self.started = self.clock.now();
        Ok(receipt.queued)
    }
    /// A poll can finish before a foreground admission but be rendered after
    /// it. Only reconcile admissions covered by that poll's captured fence.
    pub(super) fn pending(&mut self, receipts: &[runtime::Receipt], through: u64) -> Vec<String> {
        pending(&mut self.queued, receipts, through)
    }
    /// The foreground has retained every full recovered prompt in its editor
    /// and bounded history. Background polling or channel send is not delivery.
    pub(super) fn acknowledge(&self, through: u64) -> Result<()> {
        self.client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .acknowledge(through)
    }
    pub(super) fn settle(
        &self,
        base: Option<&lh_core::record::Settings>,
        now: &lh_core::record::Settings,
        effort: Option<lh_core::wire::Effort>,
    ) -> Result<()> {
        self.client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .settle(base, now, effort)
            .map(|_| ())
    }
    pub(super) fn start(&mut self, cfg: &Config, task: Task, seen: Option<u64>) -> Result<()> {
        let mut client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        client.configure(cfg)?;
        if client.current_run() != self.observed {
            return Err(Error::new("RuntimeChanged"));
        }
        let receipt = client
            .admit(Admit {
                task,
                seen,
                expected: self.observed,
                scripted: false,
                name: None,
            })?
            .receipt;
        self.admitted.store(receipt.id, Ordering::Relaxed);
        self.observed = Some(receipt.run);
        self.running.store(receipt.run, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
        self.started = self.clock.now();
        Ok(())
    }
    /// The next message the reader posted, if one waits.
    pub(super) fn next(&mut self) -> std::result::Result<Message, TryRecvError> {
        if self.inbox.is_empty() {
            let batch = self.receiver.as_ref().unwrap().try_recv()?;
            self.inbox.extend(batch);
        }
        self.inbox.pop_front().ok_or(TryRecvError::Empty)
    }
    /// Wait up to `wait` for the reader to post something; true when a
    /// message waits, false when the reader is gone.
    pub(super) fn wait(&mut self, wait: Duration) -> bool {
        if !self.inbox.is_empty() {
            return true;
        }
        match self.receiver.as_ref().unwrap().recv_timeout(wait) {
            Ok(batch) => {
                self.inbox.extend(batch);
                true
            }
            Err(RecvTimeoutError::Timeout) => true,
            Err(RecvTimeoutError::Disconnected) => false,
        }
    }
    /// One exact question, never a newer run or an automatically retried answer.
    pub(super) fn answer(&self, run: u64, id: u64, choice: Approval) -> Result<()> {
        let accepted = self
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .answer(run, id, choice)?;
        if !accepted {
            return Err(Error::new("ApprovalClosed"));
        }
        Ok(())
    }
    /// Force delivery only to the run rendered by the foreground. Unlike a
    /// plain stop, this permits the authority's explicitly requested follow-up.
    pub(super) fn send_now(&self) -> Result<bool> {
        let Some(run) = self.observed else {
            return Ok(false);
        };
        let accepted = self
            .client
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send_now(run)?;
        if accepted {
            // Ignore buffered approvals from the interrupted run. Observing
            // the successor clears this before its approvals are published.
            self.cancelled.store(true, Ordering::Relaxed);
        }
        Ok(accepted)
    }
    /// Ask the authority to cancel the run this view saw. None when this view
    /// saw no run: another lh process then owns the turn it follows, and only
    /// that process's runtime can cancel it. A transport error is the
    /// caller's to show: it says nothing about whether the turn ended.
    pub(super) fn stop(&self) -> Result<Option<Stop>> {
        let Some(run) = self.run() else {
            return Ok(None);
        };
        let client = self.client.lock().unwrap_or_else(|e| e.into_inner());
        let stop = client.stop(run)?;
        if stop == Stop::Stopped {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        Ok(Some(stop))
    }
    pub(super) fn stopped(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
    pub(super) fn discard_input(&self, keys: &mut Keys) -> Result<bool> {
        discard(|| keys.read(Duration::ZERO))
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop_reader.store(true, Ordering::Relaxed);
        self.inbox.clear();
        // End the watch the reader waits on, even when the runtime cannot
        // be asked.
        (self.client.lock().unwrap_or_else(|e| e.into_inner())).close_watch();
        // Release a blocked local display send before joining the reader.
        self.receiver.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// Input buffered before an approval was displayed is not an action on that
/// question or its run. Drain boundedly; report excess, never cancel from it.
fn discard(mut next: impl FnMut() -> Result<Option<Input>>) -> Result<bool> {
    for _ in 0..64 {
        if next()?.is_none() {
            return Ok(false);
        }
    }
    Ok(next()?.is_some())
}
/// The reader's end of the channel, the batch it fills, and the view's wake
/// pipe.
struct Outbox {
    channel: SyncSender<Vec<Message>>,
    wake: Arc<Wake>,
    batch: Vec<Message>,
    bytes: usize,
}
impl Outbox {
    fn new(channel: SyncSender<Vec<Message>>, wake: Arc<Wake>) -> Self {
        Self {
            channel,
            wake,
            batch: Vec::new(),
            bytes: 0,
        }
    }
    /// Add `message` to the batch.
    fn post(&mut self, message: Message) {
        self.batch.push(message);
    }
    /// Add `message`, about `bytes` of session text, and send the batch
    /// once it holds `BATCH_BYTES`.
    fn carry(&mut self, message: Message, bytes: usize) -> Result<()> {
        self.post(message);
        self.bytes = self.bytes.saturating_add(bytes);
        match self.bytes >= BATCH_BYTES {
            true => self.send(),
            false => Ok(()),
        }
    }
    /// Send the batch, if it holds anything. A send that finds the channel
    /// full wakes the view first, so a view that sleeps until it is woken
    /// drains it.
    fn send(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        self.bytes = 0;
        let batch = std::mem::take(&mut self.batch);
        let batch = match self.channel.try_send(batch) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Full(batch)) => batch,
            Err(TrySendError::Disconnected(_)) => return Err(Error::new("OutputFailed")),
        };
        self.wake.poke();
        (self.channel.send(batch)).map_err(|_| Error::new("OutputFailed"))
    }
}
/// One thing the view shows: a record the log holds, or an event a turn wrote
/// to its live file, each at the log length it stood at.
pub(super) struct Seen {
    pub log_end: Option<u64>,
    pub event: Event,
}
impl Seen {
    /// Records at the cutoff are already shown; transient events at equality
    /// belong to the live reply after that record. Check when applying, not
    /// while reading: the view may have reread its log in the meantime.
    pub(super) fn after(&self, cutoff: u64) -> bool {
        self.log_end.is_none_or(|end| match self.event {
            Event::Record(_) => end > cutoff,
            _ => end >= cutoff,
        })
    }
}
/// What the background thread reads: the session through its follower, and
/// what no file holds — the approvals, the prompts waiting, the warnings,
/// the run itself — from the authority's `Status`, whole, every time; and
/// the children's spending and activity, from their logs.
struct Files {
    path: PathBuf,
    sessions: PathBuf,
    follower: Follower,
    spending: session::spending::Spending,
    /// The children as the view was last told: only a change is news.
    spent: Option<(UsageTotal, Vec<Child>)>,
    questions: BTreeMap<(u64, u64), Question>,
    pending: Option<(Vec<runtime::Receipt>, u64)>,
    /// The last run whose end this view reported.
    ended: Option<u64>,
    /// The busy state and admission this view was last told of.
    observed: Option<(Option<u64>, u64)>,
    warming: Option<lh_core::warming::Status>,
    log_failed: Option<bool>,
    /// The log length a failed read was last reported at: a log that stays
    /// unreadable is announced once, not on every tick.
    trouble: Option<u64>,
    /// The first `Status` names no news: an old end is not this view's.
    joined: bool,
}
impl Files {
    fn new(path: &Path, sessions: &Path, start: u64) -> Self {
        Self {
            path: path.to_owned(),
            sessions: sessions.to_owned(),
            follower: Follower::new(path, start),
            spending: session::spending::Spending::new(path),
            spent: None,
            questions: BTreeMap::new(),
            pending: None,
            ended: None,
            observed: None,
            warming: None,
            log_failed: None,
            trouble: None,
            joined: false,
        }
    }
    /// Post what the files hold that the view has not seen, then what no
    /// file holds, then the children.
    fn read(
        &mut self,
        outbox: &mut Outbox,
        incarnation: &str,
        status: lh_host::client::Status,
        through: u64,
        stop: &Flag,
    ) -> Result<()> {
        self.follow(outbox, incarnation, &status)?;
        self.publish(outbox, status, through)?;
        self.children(outbox, stop);
        Ok(())
    }
    /// Every chunk the answer covers, in the follower's order.
    fn follow(
        &mut self,
        outbox: &mut Outbox,
        incarnation: &str,
        status: &lh_host::client::Status,
    ) -> Result<()> {
        loop {
            let before = self.follower.bytes();
            let followed = match self.follower.read(incarnation, status) {
                Ok(Some(followed)) => followed,
                // The log no longer goes on from what was read: the view
                // rereads it whole, and so does this reader.
                Ok(None) => {
                    let end = self.log_len();
                    self.follower = Follower::new(&self.path, end);
                    outbox.post(Message::Resync);
                    return Ok(());
                }
                // A line this reader cannot pass, or a file it cannot open:
                // the view rereads the log whole. One report for this
                // length, so a log that stays damaged is not announced every
                // tick.
                Err(_) => {
                    let end = self.log_len();
                    if self.trouble != Some(end) {
                        self.trouble = Some(end);
                        outbox.post(Message::Resync);
                    }
                    return Ok(());
                }
            };
            self.trouble = None;
            let mut last = before;
            for item in followed.items {
                let (seen, bytes) = match item {
                    Item::Record { end, record } => {
                        let bytes = end.saturating_sub(last) as usize;
                        last = end;
                        let seen = Seen {
                            log_end: Some(end),
                            event: Event::Record(record),
                        };
                        (seen, bytes)
                    }
                    Item::Live { line, .. } => {
                        let Some(event) = crate::turn::event(&line.kind) else {
                            continue;
                        };
                        let bytes = match &line.kind {
                            lh_core::live::Kind::Delta { content, .. } => content.len(),
                            _ => 0,
                        };
                        let seen = Seen {
                            log_end: Some(line.at),
                            event,
                        };
                        (seen, bytes)
                    }
                };
                outbox.carry(Message::Event(seen), bytes)?;
            }
            if !followed.more {
                return Ok(());
            }
        }
    }
    fn log_len(&self) -> u64 {
        std::fs::metadata(self.path.join(session::LOG)).map_or(0, |meta| meta.len())
    }
    /// The children's spending, and what each running child is doing: read
    /// here, not on the UI thread.
    fn children(&mut self, outbox: &mut Outbox, stop: &Flag) {
        let snapshot = self.spending.update(stop);
        let mut agents: Vec<_> = (snapshot.agents.into_iter())
            .map(|agent| {
                let id = session::id::argument(Some(&self.sessions), &agent.path);
                let name = id.rsplit('/').next().unwrap_or(&id).to_owned();
                // A running child says what it is doing, as the turn's own
                // rule names it; an idle one says nothing and keeps no row.
                let (activity, since) = match agent.busy {
                    true => session::list::working(&agent.path).ok().flatten(),
                    false => None,
                }
                .map_or((None, None), |(activity, since)| {
                    (Some(activity), since.map(lh_core::Moment::from_millis))
                });
                Child {
                    id,
                    name,
                    busy: agent.busy,
                    activity,
                    since,
                }
            })
            .collect();
        agents.sort_by(|a, b| b.busy.cmp(&a.busy).then_with(|| a.name.cmp(&b.name)));
        let spent = (snapshot.total, agents);
        if self.spent.as_ref() != Some(&spent) {
            self.spent = Some(spent.clone());
            outbox.post(Message::Spending(spent.0, spent.1));
        }
    }
    fn publish(
        &mut self,
        outbox: &mut Outbox,
        status: lh_host::client::Status,
        through: u64,
    ) -> Result<()> {
        // Post it when it changes, not every tick: a view that is told the
        // same busy state again has nothing to apply.
        let current = (status.busy, through);
        if self.observed != Some(current) {
            outbox.post(Message::Observed(current.0, current.1));
            self.observed = Some(current);
        }
        let (resolved, added) = Question::replace(&mut self.questions, status.questions);
        for question in resolved {
            outbox.post(Message::Resolved(question.run, question.id));
        }
        for id in added {
            outbox.post(Message::Approval(self.questions[&id].clone()));
        }
        if !status.returned.is_empty() {
            outbox.post(Message::Returned(status.returned));
        }
        for (_, content) in status.warnings {
            outbox.post(Message::Event(Seen {
                log_end: None,
                event: Event::Warning { content },
            }));
        }
        let current = (status.queued, through);
        if self.pending.as_ref() != Some(&current) {
            outbox.post(Message::Pending(current.0.clone(), through));
            self.pending = Some(current);
        }
        if self.warming.as_ref() != Some(&status.warming) {
            outbox.post(Message::Warming(status.warming.clone()));
            self.warming = Some(status.warming);
        }
        if self.log_failed != Some(status.log_failed) {
            outbox.post(Message::LogFailed(status.log_failed));
            self.log_failed = Some(status.log_failed);
        }
        if !std::mem::replace(&mut self.joined, true) {
            self.ended = status.failure.as_ref().map(|failure| failure.run);
            return Ok(());
        }
        let Some(failure) = &status.failure else {
            return Ok(());
        };
        if Some(failure.run) == self.ended || status.busy == Some(failure.run) {
            return Ok(());
        }
        outbox.post(Message::Finished(failure.clone()));
        self.ended = Some(failure.run);
        Ok(())
    }
}

/// Keep full local queue text only while the authority still holds its exact
/// receipt, or while the snapshot predates that admission. Repeated identical
/// prompts are separate receipts, never removed by matching their text.
fn pending(
    queued: &mut BTreeMap<u64, (runtime::Receipt, String)>,
    receipts: &[runtime::Receipt],
    through: u64,
) -> Vec<String> {
    queued.retain(|id, (receipt, _)| {
        *id > through
            || receipts
                .iter()
                .any(|held| held.client == receipt.client && held.id == receipt.id)
    });
    queued.values().map(|(_, text)| text.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::testing::start;
    /// An outbox, and what it sent, a message at a time.
    fn outbox() -> (Outbox, Receiver<Vec<Message>>) {
        let (channel, receiver) = mpsc::sync_channel(8);
        (Outbox::new(channel, Wake::new().unwrap()), receiver)
    }
    fn sent(sender: &mut Outbox, receiver: &Receiver<Vec<Message>>) -> Vec<Message> {
        sender.send().unwrap();
        receiver.try_iter().flatten().collect()
    }
    fn receipt(client: &str, id: u64) -> runtime::Receipt {
        runtime::Receipt {
            client: client.into(),
            id,
            run: 1,
            queued: true,
        }
    }
    fn status(busy: Option<u64>, questions: Vec<Question>) -> lh_host::client::Status {
        lh_host::client::Status {
            incarnation: "incarnation".into(),
            warming: lh_core::warming::Status::default(),
            busy,
            seen: Some(10),
            queued: Vec::new(),
            questions,
            returned: Vec::new(),
            failure: None,
            ended: None,
            warnings: Vec::new(),
            log_failed: false,
        }
    }
    #[test]
    fn idle_warming_status_changes_are_delivered_once_without_log_activity() {
        let mut files = Files::new(Path::new("."), Path::new("."), 10);
        let (mut sender, receiver) = outbox();
        files
            .publish(&mut sender, status(None, Vec::new()), 0)
            .unwrap();
        sent(&mut sender, &receiver);
        let mut update = status(None, Vec::new());
        update.warming = lh_core::warming::Status {
            state: lh_core::warming::State::Refreshing,
            reason: None,
            next_at_ms: None,
            decision: None,
        };
        files.publish(&mut sender, update.clone(), 0).unwrap();
        let messages = sent(&mut sender, &receiver);
        assert_eq!(messages.len(), 1);
        assert!(matches!(&messages[0], Message::Warming(warming) if warming == &update.warming));
        files.publish(&mut sender, update, 0).unwrap();
        assert!(sent(&mut sender, &receiver).is_empty());
    }

    #[test]
    fn a_new_runs_observation_precedes_its_approval() {
        let mut files = Files::new(Path::new("."), Path::new("."), 10);
        let asked = Question {
            id: 1,
            run: 2,
            tool_call_id: "new".into(),
            call: "true".into(),
            details: String::new(),
            child: None,
            why: "ask".into(),
        };
        let (mut sender, receiver) = outbox();
        files
            .publish(&mut sender, status(Some(2), vec![asked.clone()]), 0)
            .unwrap();
        let messages = sent(&mut sender, &receiver);
        let mut messages = messages.into_iter();
        assert!(matches!(
            messages.next(),
            Some(Message::Observed(Some(2), 0))
        ));
        let Some(Message::Approval(question)) = messages.next() else {
            panic!("missing question");
        };
        let now = Instant::now();
        let clock = Clock::test(None);
        let mut state = State::new(
            super::super::state::Meta::default(),
            super::super::state::Host::default(),
            clock,
        );
        state.ask_display(question, now);
        assert!(matches!(
            state.answer(
                &Input::Key(lh_core::keys::Key::new(Code::Char('y'))),
                now + Duration::from_secs(1)
            ),
            super::super::state::Action::Answer { run: 2, id: 1, .. }
        ));
        files
            .publish(&mut sender, status(Some(2), vec![asked]), 0)
            .unwrap();
        assert!(
            !sent(&mut sender, &receiver)
                .iter()
                .any(|message| matches!(message, Message::Approval(_))),
            "a later snapshot must not resurrect the dismissed question"
        );
    }
    #[test]
    fn a_prompt_whose_answer_was_lost_may_have_been_sent() {
        use super::super::{Ui, state::Action, terminal};
        use lh_testkit::{self, config, tempdir};
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        lh_testkit::write(
            &path,
            config(serde_json::json!({
                "endpoint": "http://127.0.0.1:1", "model": "fixture",
                "allow_http": true,
            })),
        );
        let cfg = Config::load(&path, None).unwrap();
        let sessions = tmp.path().join("sessions");
        lh_host::file::create_dir(&sessions).unwrap();
        let clock = Clock::test(None);
        let mut ui = Ui::new(cfg.clone(), &path, &sessions, clock.clone()).unwrap();
        let worker = Worker::connect(
            &cfg,
            &sessions.join("shared"),
            &sessions,
            Some(0),
            None,
            clock,
            Wake::new().unwrap(),
        )
        .unwrap();
        worker.client.lock().unwrap().sever();
        ui.worker = Some(worker);
        let send = Action::Send("only once".into());
        assert!(!ui.act(send, &mut terminal::tests::undrawn()).unwrap());
        // The text stays, but the view does not claim the runtime never
        // took it.
        assert_eq!(ui.state.prompt.text, "only once");
        let shown: Vec<String> = ui.state.take().iter().map(|line| line.text()).collect();
        assert!(
            shown
                .iter()
                .any(|line| line.contains("may have been sent; check the transcript")),
            "{shown:?}"
        );
        assert!(!shown.iter().any(|line| line.contains("the prompt is back")));
    }
    #[test]
    fn a_delayed_answer_rearms_the_next_question_after_the_authority_call() {
        use super::super::{Ui, state::Action, terminal};
        use lh_testkit::{self, config, tempdir};
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        lh_testkit::write(
            &path,
            config(serde_json::json!({
                "endpoint": "http://127.0.0.1:1", "model": "fixture",
                "allow_http": true,
            })),
        );
        let cfg = Config::load(&path, None).unwrap();
        let sessions = tmp.path().join("sessions");
        lh_host::file::create_dir(&sessions).unwrap();
        let clock = Clock::test(None);
        let mut ui = Ui::new(cfg.clone(), &path, &sessions, clock.clone()).unwrap();
        ui.worker = Some(
            Worker::connect(
                &cfg,
                &sessions.join("shared"),
                &sessions,
                Some(0),
                None,
                clock.clone(),
                Wake::new().unwrap(),
            )
            .unwrap(),
        );
        for id in 1..=2 {
            ui.state.ask_display(
                Question {
                    id,
                    run: 1,
                    tool_call_id: format!("call-{id}"),
                    call: "true".into(),
                    details: String::new(),
                    child: None,
                    why: "ask".into(),
                },
                clock.now(),
            );
        }
        clock.advance(Duration::from_millis(400));
        let yes = Input::Key(lh_core::keys::Key::new(Code::Char('y')));
        let action = ui.state.answer(&yes, clock.now());
        assert!(matches!(action, Action::Answer { run: 1, id: 1, .. }));
        let client = Arc::clone(&ui.worker.as_ref().unwrap().client);
        let mut ui = thread::scope(|scope| {
            let held = client.lock().unwrap();
            let (entered, waiting) = mpsc::channel();
            let answered = scope.spawn(move || {
                entered.send(()).unwrap();
                assert!(!ui.act(action, &mut terminal::tests::undrawn()).unwrap());
                ui
            });
            waiting.recv().unwrap();
            // The foreground cannot finish its answer while this lock is held.
            // More than a full guard elapses before the next presentation.
            clock.advance(Duration::from_millis(600));
            drop(held);
            answered.join().unwrap()
        });
        assert_eq!(ui.state.message, "ApprovalClosed");
        assert_eq!(
            ui.state.answer(&yes, clock.now()),
            Action::None,
            "input buffered during the blocked answer cannot approve its successor"
        );
        clock.advance(Duration::from_millis(400));
        assert!(matches!(
            ui.state.answer(&yes, clock.now()),
            Action::Answer {
                run: 1,
                id: 2,
                choice: Approval::AllowOnce
            }
        ));
    }

    #[test]
    fn an_approval_input_flood_never_implies_cancellation() {
        let mut input = (0..65).map(|_| Input::Key(lh_core::keys::Key::new(Code::Char('y'))));
        assert!(discard(|| Ok(input.next())).unwrap());
        let mut input = [Input::Key(lh_core::keys::Key::new(Code::Esc))].into_iter();
        assert!(
            !discard(|| Ok(input.next())).unwrap(),
            "even a buffered Esc belongs to the old display"
        );
    }

    #[test]
    fn a_poll_before_foreground_application_cannot_cancel_or_submit_to_a_successor() {
        use lh_testkit::{self, HANG, Peer, call, chat, config, response, tempdir};
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(serde_json::json!([call(0, "first", "true")])))),
            response(&chat(None)),
            response(&chat(Some(serde_json::json!([call(
                0,
                "successor",
                "true"
            )])))),
        ]);
        let path = tmp.path().join("config.json");
        lh_testkit::write(
            &path,
            config(serde_json::json!({
                "endpoint": peer.url, "model": "fixture", "policy": {},
            })),
        );
        let cfg = Config::load(&path, None).unwrap();
        let sessions = tmp.path().join("sessions");
        lh_host::file::create_dir(&sessions).unwrap();
        let session = sessions.join("shared");
        let clock = Clock::test(None);
        let mut worker = Worker::connect(
            &cfg,
            &session,
            &sessions,
            Some(0),
            None,
            clock.clone(),
            Wake::new().unwrap(),
        )
        .unwrap();
        worker.submit(&cfg, "first visible work", Some(0)).unwrap();
        let first = worker.run().unwrap();
        let other = Client::open(
            &cfg,
            &session,
            &sessions,
            None,
            clock,
            crate::runtime::START,
        )
        .unwrap();
        let end = Instant::now() + HANG;
        let first_question = loop {
            while worker.next().is_ok() {} // receive without foreground application
            let update = other.status(true).unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                break question;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        };
        assert_eq!(first_question.run, first);
        assert!(
            other
                .answer(first, first_question.id, Approval::Deny)
                .unwrap()
        );
        loop {
            while worker.next().is_ok() {}
            if other.status(true).unwrap().busy.is_none() {
                break;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        }
        let successor = start(&other, Task::Prompt("undisplayed successor".into()), None).unwrap();
        let mut named = None;
        loop {
            // Read, never apply: this test is about what transport progress
            // alone may change.
            while let Ok(message) = worker.next() {
                if let Message::Observed(run, _) = message {
                    named = run;
                }
            }
            if named == Some(successor.run)
                && other
                    .status(true)
                    .unwrap()
                    .questions
                    .iter()
                    .any(|q| q.run == successor.run)
            {
                break;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        }
        assert_eq!(
            worker
                .answer(first, first_question.id, Approval::AllowOnce)
                .unwrap_err()
                .name(),
            "ApprovalClosed"
        );
        assert_eq!(
            worker.run(),
            Some(first),
            "transport progress is not display authority"
        );
        assert_eq!(
            worker.stop().unwrap(),
            Some(Stop::Ended),
            "the stale run ended before this stop"
        );
        assert!(
            !worker.stopped(),
            "a refused stale cancel is not cancellation of the new run"
        );
        let still_running = other.status(true).unwrap();
        assert_eq!(still_running.busy, Some(successor.run));
        assert!(
            still_running
                .questions
                .iter()
                .any(|q| q.run == successor.run)
        );
        assert_eq!(
            worker
                .submit(&cfg, "delayed input", None)
                .unwrap_err()
                .name(),
            "RuntimeChanged"
        );
        assert!(
            other.status(true).unwrap().queued.is_empty(),
            "delayed input was not queued into the successor"
        );
        worker.cancelled.store(true, Ordering::Relaxed); // a preceding run's accepted cancel
        worker.observe(Some(successor.run), worker.admitted.load(Ordering::Relaxed));
        assert!(
            !worker.stopped(),
            "a new observed run can show its own approvals"
        );
        assert_eq!(worker.run(), Some(successor.run));
        assert_eq!(worker.stop().unwrap(), Some(Stop::Stopped));
        loop {
            while worker.next().is_ok() {}
            if other.status(true).unwrap().busy.is_none() {
                break;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        }
        drop(worker);
        drop(other);
        assert_eq!(peer.finish().len(), 3);
    }

    #[test]
    fn an_idle_view_takes_no_watch_answer_without_a_change() {
        use lh_testkit::{self, config, tempdir, until};
        let tmp = tempdir();
        let path = tmp.path().join("config.json");
        lh_testkit::write(
            &path,
            config(serde_json::json!({
                "endpoint": "http://127.0.0.1:1", "model": "fixture",
                "allow_http": true,
            })),
        );
        let cfg = Config::load(&path, None).unwrap();
        let sessions = tmp.path().join("sessions");
        lh_host::file::create_dir(&sessions).unwrap();
        let session = sessions.join("shared");
        let clock = Clock::test(None);
        let wake = Wake::new().unwrap();
        let mut worker = Worker::connect(
            &cfg,
            &session,
            &sessions,
            Some(0),
            None,
            clock.clone(),
            wake,
        )
        .unwrap();
        let other = Client::open(
            &cfg,
            &session,
            &sessions,
            None,
            clock,
            crate::runtime::START,
        )
        .unwrap();
        let ticket = worker.fresh();
        assert!(until(|| {
            while worker.next().is_ok() {}
            worker.rounds() >= ticket
        }));
        let watched = worker.watched();
        for _ in 0..1000 {
            assert!(other.status(true).unwrap().busy.is_none());
        }
        assert!(worker.next().is_err(), "nothing was posted");
        assert_eq!(
            worker.watched(),
            watched,
            "nothing changed, so nothing woke the view's reader"
        );
        drop(worker);
        drop(other);
    }
    #[test]
    fn a_warning_reaches_the_view_once_and_a_note_is_the_live_files_work() {
        let mut files = Files::new(Path::new("."), Path::new("."), 10);
        let (mut sender, receiver) = outbox();
        let mut warned = status(None, Vec::new());
        warned.warnings = vec![(1, "old HTTP warning".into())];
        files.publish(&mut sender, warned, 0).unwrap();
        files
            .publish(&mut sender, status(None, Vec::new()), 0)
            .unwrap();
        let events: Vec<_> = sent(&mut sender, &receiver)
            .into_iter()
            .filter_map(|message| match message {
                Message::Event(line) => Some(line.event),
                _ => None,
            })
            .collect();
        // The authority hands a warning over once, from its memory: no file
        // holds it and no replay carries it.
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Warning { content } if content == "old HTTP warning"))
                .count(),
            1
        );
        assert!(
            events
                .iter()
                .all(|event| matches!(event, Event::Warning { .. }))
        );
    }
    #[test]
    fn pending_snapshots_distinguish_identical_inputs_and_preserve_newer_admissions() {
        let first = receipt("view", 3);
        let second = receipt("view", 7);
        let mut queued = BTreeMap::from([
            (3, (first.clone(), "same\nfull text".into())),
            (7, (second.clone(), "same\nfull text".into())),
        ]);
        assert_eq!(
            pending(&mut queued, &[], 2).len(),
            2,
            "old poll cannot erase either admission"
        );
        assert_eq!(
            pending(&mut queued, &[], 3),
            ["same\nfull text"],
            "only observed consumed receipt is removed"
        );
        let successor = runtime::Receipt { run: 2, ..second };
        assert_eq!(
            pending(&mut queued, &[successor], 9),
            ["same\nfull text"],
            "follow-up keeps admission identity"
        );
        assert!(
            pending(&mut queued, &[receipt("another", 7)], 9).is_empty(),
            "another view's id is not this input"
        );
    }
    #[test]
    fn resync_clears_consumed_receipts_without_replayed_input_events() {
        let mut queued = BTreeMap::from([(1, (receipt("view", 1), "consumed".into()))]);
        assert!(pending(&mut queued, &[], 1).is_empty());
        assert!(queued.is_empty());
    }
}
