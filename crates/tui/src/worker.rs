//! A terminal view of the private shared-session authority. Dropping this
//! adapter detaches the view; only an explicit stop cancels accepted work.
use super::START;
#[cfg(test)]
use super::{
    input::{Code, Input},
    state::State,
};
use lh_core::authority as runtime;
use lh_core::authority::Question;
use lh_core::error::{Error, Result};
use lh_core::event::{Event, Task};
use lh_core::lock;
use lh_core::policy::Approval;
use lh_core::projection::Answer;
use lh_core::usage::UsageTotal;
use lh_front::state::Child;
use lh_host::client::{Admission, Admit, Client, Stop};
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

/// Observes the watch's reply under the foreground Client mutex, after all watch transport locks
/// have been released. Rejected replies contribute only warnings. A supplied snapshot must still
/// match every successful foreground launch, and replay and source freshness are required first.
fn observe_watch(
    client: &Client,
    watcher: &Client,
    status: &mut lh_host::client::Status,
    launches: &Launches,
    current: Option<WatchAt>,
) -> Result<()> {
    if !client.same(watcher)
        || client.incarnation != watcher.incarnation
        || status.incarnation != client.incarnation
    {
        return Err(Error::new("RuntimeIncarnation"));
    }
    if current.is_some_and(|at| launches.current(at.epoch)) {
        client.observe_status(status);
    } else {
        client.observe_warnings(status);
    }
    Ok(())
}

/// The bytes of session text one batch of messages carries, about: the reader sends a batch at this
/// size or at the end of a round, whichever comes first, and the channel holds `BATCHES` of them.
const BATCH_BYTES: usize = 256 * 1024;
const BATCHES: usize = 8;

pub(crate) enum Message {
    Status(Option<lh_core::status::Status>),
    Event(Seen),
    /// FIFO barrier before a fresh live replay from a completed owner seed.
    Replayed(u64),
    Approval(Question),
    Resolved(u64, u64),
    Resync,
    Returned(Vec<runtime::Returned>),
    Pending(Vec<runtime::Receipt>, u64),
    /// Run, prompt-receipt watermark, and independent all-launch epoch.
    Observed(Option<u64>, u64, u64),
    Finished(runtime::Failure),
    /// The children's spending and one row per child, read off the UI thread.
    Spending(UsageTotal, Vec<Child>),
    Warming(lh_core::warming::Status),
    LogFailed(bool),
    Failed(Error),
    /// The runtime stopped answering: the view reconnects.
    Lost(Error),
}
/// Holds one bounded request and its FIFO epoch, which starts no new reader, connection or
/// transcript. Old live batches cannot race a completed foreground owner seed into the view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReplayAt {
    epoch: u64,
    revision: [u64; 2],
    end: u64,
}
#[derive(Debug, PartialEq, Eq)]
enum ReplayState {
    Waiting,
    Current,
    Replaced,
}
#[derive(Default)]
struct Replay {
    requested: Arc<Mutex<Option<ReplayAt>>>,
    epoch: u64,
    waiting: Option<u64>,
}
impl Replay {
    fn request(&mut self, revision: [u64; 2], end: u64) {
        self.epoch = self.epoch.wrapping_add(1);
        self.waiting = Some(self.epoch);
        *lock(&self.requested) = Some(ReplayAt {
            epoch: self.epoch,
            revision,
            end,
        });
    }
    fn take(&mut self, message: Message) -> Option<Message> {
        match message {
            Message::Replayed(epoch) => {
                if self.waiting == Some(epoch) {
                    self.waiting = None;
                }
                None
            }
            Message::Event(Seen {
                event: Event::Warning { .. },
                ..
            }) => Some(message),
            Message::Event(_) | Message::Resync | Message::Finished(_)
                if self.waiting.is_some() =>
            {
                None
            }
            other => Some(other),
        }
    }
}
/// Holds a snapshot taken under the foreground Client mutex, just before a watch. Prompt
/// identities and launch freshness use separate counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WatchAt {
    epoch: u64,
    admitted: u64,
}
#[derive(Default)]
struct Launches {
    epoch: AtomicU64,
    admitted: AtomicU64,
}
impl Launches {
    /// Runs under the foreground Client mutex for every successful launch, including same-run queue
    /// admissions and receipt-less controls.
    fn accepted(&self, admission: &Admission) {
        if let Some(input) = &admission.receipt {
            self.admitted.store(input.id, Ordering::Relaxed);
        }
        self.epoch.fetch_add(1, Ordering::Relaxed);
    }
    fn capture(&self) -> WatchAt {
        WatchAt {
            epoch: self.epoch.load(Ordering::Relaxed),
            admitted: self.admitted.load(Ordering::Relaxed),
        }
    }
    fn current(&self, epoch: u64) -> bool {
        epoch == self.epoch.load(Ordering::Relaxed)
    }
    /// Drops a reply that may have been fresh at the reader but queued across a launch, before
    /// either the Worker or the portable view observes its run.
    fn take(&self, message: Message) -> Option<Message> {
        match message {
            Message::Observed(_, _, epoch) if !self.current(epoch) => None,
            other => Some(other),
        }
    }
}

/// One child as the strip shows it: its session id, its name within the
/// session, what it does, and when its run began, on this view's clock. The
/// record times the start on the wall clock, which is not this clock's origin.
fn agent_row(clock: &Clock, sessions: &Path, agent: session::spending::Agent) -> Child {
    let id = session::id::argument(Some(sessions), &agent.path);
    let name = id.rsplit('/').next().unwrap_or(&id).to_owned();
    Child {
        id,
        name,
        busy: agent.busy == Some(true),
        activity: agent.activity,
        since: agent.started_ms.map(|at| clock.moment_of_wall(at)),
    }
}

pub(crate) struct Worker {
    pub(crate) started: Instant,
    pub(crate) receiver: Option<Receiver<Vec<Message>>>,
    inbox: VecDeque<Message>,
    replay: Replay,
    client: Arc<Mutex<Client>>,
    running: Arc<AtomicU64>,
    observed: Option<u64>,
    launches: Arc<Launches>,
    queued: BTreeMap<u64, (runtime::Receipt, String)>,
    cancelled: Flag,
    seen: Arc<AtomicU64>,
    stop_reader: Arc<Flag>,
    thread: Option<JoinHandle<()>>,
    clock: Clock,
    /// The last ticket a finished round of the reader began after: each round posts all it
    /// found before it counts. A test asks for a ticket and waits for a round that began after
    /// it, not for time to pass.
    #[cfg(test)]
    rounds: Arc<AtomicU64>,
    /// The tickets tests asked for; a new one makes the reader ask the runtime again at once.
    #[cfg(test)]
    asked: Arc<AtomicU64>,
    /// The watch answers the reader took: an idle view takes none.
    #[cfg(test)]
    watched: Arc<AtomicU64>,
}
impl Worker {
    /// Opens a view of the session at `path`. Its reader waits on the runtime's watch, reads what
    /// changed and pokes `wake` once it has posted it.
    pub(crate) fn connect(
        cfg: &Config,
        path: &Path,
        sessions: &Path,
        seen: Option<u64>,
        name: Option<&str>,
        clock: Clock,
        wake: Arc<Wake>,
    ) -> Result<Self> {
        let client = Client::open(cfg, path, sessions, name, clock.clone(), START)?;
        Self::attached(client, path, sessions, seen, clock, wake)
    }
    /// Reuses the connection that captured and materialized the seed, so no detach interval can
    /// discard the resident owner between prepare and following.
    pub(crate) fn attached(
        client: Client,
        path: &Path,
        sessions: &Path,
        seen: Option<u64>,
        clock: Clock,
        wake: Arc<Wake>,
    ) -> Result<Self> {
        client.receive()?;
        let initial_run = client.current_run().unwrap_or(0);
        let watcher = client.clone();
        let client = Arc::new(Mutex::new(client));
        let foreground = Arc::clone(&client);
        let running = Arc::new(AtomicU64::new(initial_run));
        let launches = Arc::new(Launches::default());
        let launched = Arc::clone(&launches);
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
        let replay = Replay::default();
        let requested = replay.requested.clone();
        let reading_clock = clock.clone();
        let thread = thread::Builder::new()
            .name("session-view".into())
            .spawn(move || {
                let mut outbox = Outbox::new(channel, wake);
                // The foreground has already replayed what it shows; this
                // reader follows on from there.
                let mut files = Files::new(&session_path, &sessions, start, reading_clock);
                files.replay = Some(requested.clone());
                let mut since = 0;
                'read: while !stop.load(Ordering::Relaxed) {
                    // A round ends in the next watch, or in the message
                    // that ends this reader.
                    let ended = 'round: {
                        #[cfg(test)]
                        let ticket = wanted.load(Ordering::SeqCst);
                        // Capture both counters coherently with foreground
                        // admission. Receipt-less controls advance the epoch too.
                        let (before, replay_before) = {
                            let _client = lock(&foreground);
                            let replay = *lock(&requested);
                            (launched.capture(), replay)
                        };
                        let watch = watcher.watch_deferred(since, true);
                        if stop.load(Ordering::Relaxed) {
                            break 'read;
                        }
                        let (version, mut status) = match watch {
                            Ok(watched) => watched,
                            Err(error) => break 'round Message::Lost(error),
                        };
                        // Only this exact attachment may consume the reply. Take warnings now,
                        // before fallible owner reads, but never let an obsolete watch overwrite
                        // foreground run/offer state.
                        let observed = {
                            let client = lock(&foreground);
                            observe_watch(&client, &watcher, &mut status, &launched, None)
                        };
                        if let Err(error) = observed {
                            break 'round Message::Lost(error);
                        }
                        if let Err(error) = Files::warnings(&mut outbox, &mut status.warnings) {
                            break 'round Message::Failed(error);
                        }
                        #[cfg(test)]
                        answers.fetch_add(1, Ordering::SeqCst);
                        since = version;
                        #[cfg(test)]
                        if wanted.load(Ordering::SeqCst) != ticket {
                            since = 0;
                        }
                        let replay = *lock(&requested);
                        if !launched.current(before.epoch) || replay != replay_before {
                            // The answer predates a launch or the new seed's
                            // request. Restart without querying its obsolete source.
                            since = 0;
                            continue 'read;
                        }
                        // Status has no source revision. Query outside both application locks, then
                        // revalidate the launch epoch and exact replay request together before
                        // observing any run.
                        let facts = if replay.is_some() {
                            match watcher.facts().settled() {
                                Ok(facts) => Some(facts),
                                Err(error) => break 'round Message::Failed(error),
                            }
                        } else {
                            None
                        };
                        let resumed = {
                            let client = lock(&foreground);
                            let mut requested = lock(&requested);
                            if !launched.current(before.epoch) || *requested != replay_before {
                                Ok(ReplayState::Waiting)
                            } else {
                                let resumed = match (replay, facts) {
                                    (Some(at), Some(facts)) => {
                                        let resumed = files.resume_replay(
                                            at,
                                            status.seen,
                                            facts.revision,
                                            facts.end,
                                            &mut outbox,
                                        );
                                        if resumed != ReplayState::Waiting {
                                            *requested = None;
                                        }
                                        resumed
                                    }
                                    _ => ReplayState::Current,
                                };
                                observe_watch(
                                    &client,
                                    &watcher,
                                    &mut status,
                                    &launched,
                                    (resumed == ReplayState::Current).then_some(before),
                                )
                                .map(|()| resumed)
                            }
                        };
                        let replaced = match resumed {
                            Ok(ReplayState::Waiting) => {
                                since = 0;
                                continue 'read;
                            }
                            Ok(ReplayState::Current) => false,
                            Ok(ReplayState::Replaced) => true,
                            Err(error) => break 'round Message::Lost(error),
                        };
                        // Never follow a replaced seed's status. Its FIFO
                        // barrier releases exactly that request before the
                        // foreground reseeds. What the files hold that the
                        // view has not seen, then what no file holds, then
                        // the children: their spending changes with the
                        // session, and each change reaches this watch too.
                        let read = if replaced {
                            Ok(())
                        } else {
                            (files.follow(&mut outbox, &watcher, &status))
                                .and_then(|()| files.publish(&mut outbox, status, before))
                                .map(|()| files.children(&mut outbox, &stop, &watcher))
                        }
                        .and_then(|()| outbox.send());
                        if let Err(error) = read {
                            break 'round Message::Failed(error);
                        }
                        if files.discovering || lock(&requested).is_some() {
                            since = 0;
                        }
                        #[cfg(test)]
                        finished.store(ticket, Ordering::SeqCst);
                        outbox.wake.poke();
                        continue 'read;
                    };
                    outbox.post(ended);
                    let _ = outbox.send();
                    break;
                }
                outbox.wake.poke();
            })?;
        Ok(Self {
            started: clock.now(),
            receiver: Some(receiver),
            inbox: VecDeque::new(),
            replay,
            client,
            running,
            observed: (initial_run != 0).then_some(initial_run),
            launches,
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
    pub(crate) fn frame(&self) -> Result<Option<lh_core::record::Frame>> {
        let client = lock(&self.client);
        match client.retry(|facts| client.frame(facts.revision)) {
            Ok((_, frame)) => Ok(frame.closed("SessionChanged")?),
            Err(error) if error.name() == Error::FILE_NOT_FOUND => Ok(None),
            Err(error) => Err(error),
        }
    }
    pub(crate) fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed) != 0
    }
    /// Returns the run this view knows is live, as the authority last said and as a turn's own end
    /// report corrects it.
    pub(crate) fn live(&self) -> Option<u64> {
        Some(self.running.load(Ordering::Relaxed)).filter(|run| *run != 0)
    }
    pub(crate) fn run(&self) -> Option<u64> {
        self.observed
    }
    /// The foreground applies this, never the polling thread. The epoch fences every successful
    /// launch, independently of prompt receipt ids.
    pub(crate) fn observe(&mut self, run: Option<u64>, epoch: u64) {
        if self.launches.current(epoch) {
            if self.observed != run {
                self.cancelled.store(false, Ordering::Relaxed);
            }
            self.observed = run;
            self.running.store(run.unwrap_or(0), Ordering::Relaxed);
        }
    }
    /// Ends this run whatever a poll that predates our own admission said; the next poll names what
    /// runs now, if anything.
    pub(crate) fn finished(&mut self, run: u64) {
        if self.observed == Some(run) {
            self.observed = None;
        }
        if self.running.load(Ordering::Relaxed) == run {
            self.running.store(0, Ordering::Relaxed);
        }
    }
    /// Returns the count [`rounds`](Self::rounds) reaches once a round that began after this call
    /// has posted all it found. The watch it waits on is answered at once.
    #[cfg(test)]
    pub(crate) fn fresh(&self) -> Result<u64> {
        let ticket = self.asked.fetch_add(1, Ordering::SeqCst) + 1;
        lock(&self.client).wake()?;
        Ok(ticket)
    }
    /// Tells every view of the session about a change this one made itself. A runtime that cannot
    /// be asked is noticed by the reader.
    pub(crate) fn wake(&self) {
        let _ = lock(&self.client).wake();
    }
    #[cfg(test)]
    pub(crate) fn rounds(&self) -> u64 {
        self.rounds.load(Ordering::SeqCst)
    }
    #[cfg(test)]
    pub(crate) fn watched(&self) -> u64 {
        self.watched.load(Ordering::SeqCst)
    }
    pub(crate) fn owner(&self) -> Client {
        lock(&self.client).clone()
    }
    pub(crate) fn seen(&self) -> u64 {
        self.seen.load(Ordering::Relaxed)
    }
    pub(crate) fn rendered(&self, end: Option<u64>) {
        if let Some(end) = end {
            self.seen.fetch_max(end, Ordering::Relaxed);
        }
    }
    /// Reuses this reader and owner after a complete foreground materialization. It reads the live
    /// lines again from the new exact fence, and drops queued old deltas only until the producer's
    /// FIFO replay barrier arrives.
    pub(crate) fn replayed(&mut self, revision: [u64; 2], end: u64) {
        self.seen.store(end, Ordering::Relaxed);
        self.replay.request(revision, end);
        self.wake();
    }
    /// Sends a prompt; true when it waits for the running turn's next pause.
    pub(crate) fn submit(&mut self, cfg: &Config, text: &str, seen: Option<u64>) -> Result<bool> {
        let receipt = self.admit(cfg, Task::Prompt(text.into()), seen, false)?;
        let input = receipt.prompt_receipt()?.clone();
        if receipt.queued {
            self.queued.insert(input.id, (input, text.into()));
        }
        Ok(receipt.queued)
    }
    /// Reconciles only the admissions a poll's captured fence covers, since a poll can finish
    /// before a foreground admission but be rendered after it.
    pub(crate) fn pending(&mut self, receipts: &[runtime::Receipt], through: u64) -> Vec<String> {
        pending(&mut self.queued, receipts, through)
    }
    /// Acknowledges that the foreground retained every full recovered prompt in its editor and
    /// bounded history: background polling or a channel send is not delivery.
    pub(crate) fn acknowledge(&self, through: u64) -> Result<()> {
        lock(&self.client).acknowledge(through)
    }
    pub(crate) fn settle(
        &self,
        base: Option<&lh_core::record::Settings>,
        now: &lh_core::record::Settings,
        effort: Option<lh_core::wire::Effort>,
    ) -> Result<()> {
        lock(&self.client).settle(base, now, effort).map(|_| ())
    }
    /// Admits `task` against the run this worker observed: `exact` refuses it once another run
    /// started, where a prompt would queue into that run.
    pub(crate) fn admit(
        &mut self,
        cfg: &Config,
        task: Task,
        seen: Option<u64>,
        exact: bool,
    ) -> Result<Admission> {
        let mut client = lock(&self.client);
        client.configure(cfg)?;
        if exact && client.current_run() != self.observed {
            return Err(Error::new("RuntimeChanged"));
        }
        let receipt = client.admit(Admit {
            task,
            seen,
            expected: self.observed,
            scripted: false,
            name: None,
        })?;
        self.launches.accepted(&receipt);
        self.observed = Some(receipt.run);
        self.running.store(receipt.run, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
        self.started = self.clock.now();
        Ok(receipt)
    }
    pub(crate) fn next(&mut self) -> std::result::Result<Message, TryRecvError> {
        loop {
            if self.inbox.is_empty() {
                let batch = self.receiver.as_ref().unwrap().try_recv()?;
                self.inbox.extend(batch);
            }
            let message = self.inbox.pop_front().ok_or(TryRecvError::Empty)?;
            if let Some(message) = self
                .launches
                .take(message)
                .and_then(|message| self.replay.take(message))
            {
                return Ok(message);
            }
        }
    }
    /// Waits up to `wait` for the reader to post something; true when a message waits, false when
    /// the reader is gone.
    pub(crate) fn wait(&mut self, wait: Duration) -> bool {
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
    pub(crate) fn answer(&self, run: u64, id: u64, choice: Approval) -> Result<()> {
        let accepted = lock(&self.client).answer(run, id, choice)?;
        if !accepted {
            return Err(Error::new("ApprovalClosed"));
        }
        Ok(())
    }
    /// Forces delivery only to the run the foreground rendered. Unlike a plain stop, this permits
    /// the authority's explicitly requested follow-up.
    pub(crate) fn send_now(&self) -> Result<bool> {
        let Some(run) = self.observed else {
            return Ok(false);
        };
        let accepted = lock(&self.client).send_now(run)?;
        if accepted {
            // Ignore buffered approvals from the interrupted run. Observing
            // the successor clears this before its approvals are published.
            self.cancelled.store(true, Ordering::Relaxed);
        }
        Ok(accepted)
    }
    /// Asks the authority to cancel the run this view saw. It is `None` when this view saw no
    /// run: another lh process then owns the turn it follows, and only that process's runtime
    /// can cancel it. A transport error is the caller's to show, since it says nothing about
    /// whether the turn ended.
    pub(crate) fn stop(&self) -> Result<Option<Stop>> {
        let Some(run) = self.run() else {
            return Ok(None);
        };
        let client = lock(&self.client);
        let stop = client.stop(run)?;
        if matches!(stop, Stop::Stopped | Stop::Waiting { .. }) {
            self.cancelled.store(true, Ordering::Relaxed);
        }
        Ok(Some(stop))
    }
    pub(crate) fn stopped(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop_reader.store(true, Ordering::Relaxed);
        self.inbox.clear();
        // End the watch the reader waits on, even when the runtime cannot
        // be asked.
        (lock(&self.client)).close_watch();
        // Release a blocked local display send before joining the reader.
        self.receiver.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
/// Holds the reader's end of the channel, the batch it fills, and the view's wake pipe.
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
    fn post(&mut self, message: Message) {
        self.batch.push(message);
    }
    /// Adds `message`, about `bytes` of session text, and sends the batch once it holds
    /// `BATCH_BYTES`.
    fn carry(&mut self, message: Message, bytes: usize) -> Result<()> {
        self.post(message);
        self.bytes = self.bytes.saturating_add(bytes);
        match self.bytes >= BATCH_BYTES {
            true => self.send(),
            false => Ok(()),
        }
    }
    /// Sends the batch, if it holds anything. A send that finds the channel full wakes the view
    /// first, so a view that sleeps until it is woken drains it.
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
/// Holds one thing the view shows: a record the log holds, or an event a turn reported while it
/// ran, each at the log length it stood at.
pub(crate) struct Seen {
    pub(crate) log_end: Option<u64>,
    pub(crate) position: Option<lh_core::projection::LivePosition>,
    pub(crate) event: Event,
}
impl Seen {
    /// Records at the cutoff are already shown, while transient events at equality belong to the
    /// live reply after that record. Check this when applying, not while reading: the view may have
    /// reread its log in the meantime.
    pub(crate) fn after(&self, cutoff: u64) -> bool {
        self.log_end.is_none_or(|end| match self.event {
            Event::Record(_) => end > cutoff,
            _ => end >= cutoff,
        })
    }
}
/// Holds what the background thread reads: the session as the runtime follows it, and what no file
/// holds — the approvals, the prompts waiting, the warnings, the run itself — from the authority's
/// `Status`, whole, every time, plus the children's spending and activity from their logs.
struct Files {
    sessions: PathBuf,
    /// The view's clock: a child's record times its start on the wall clock,
    /// and its row shows it on this one.
    clock: Clock,
    cursor: lh_core::projection::Follow,
    replay: Option<Arc<Mutex<Option<ReplayAt>>>>,
    spending: session::spending::Spending,
    discovering: bool,
    /// The children as the view was last told: only a change is news.
    spent: Option<(UsageTotal, Vec<Child>)>,
    questions: BTreeMap<(u64, u64), Question>,
    pending: Option<(Vec<runtime::Receipt>, u64)>,
    /// The last run whose end this view reported.
    ended: Option<u64>,
    /// The busy state, receipt watermark and launch epoch last published.
    observed: Option<(Option<u64>, WatchAt)>,
    status: Option<lh_core::status::Status>,
    warming: Option<lh_core::warming::Status>,
    log_failed: Option<bool>,
    /// The log length a failed read was last reported at, so a log that stays unreadable is
    /// announced once and not on every tick.
    trouble: Option<u64>,
    /// Whether the first `Status` has come: an old end is not this view's, unless the runtime says
    /// this view admitted that run.
    joined: bool,
}
impl Files {
    fn new(path: &Path, sessions: &Path, start: u64, clock: Clock) -> Self {
        Self {
            sessions: sessions.to_owned(),
            clock,
            cursor: lh_core::projection::Follow {
                log: start,
                ..Default::default()
            },
            replay: None,
            spending: session::spending::Spending::new(path),
            discovering: false,
            spent: None,
            questions: BTreeMap::new(),
            pending: None,
            ended: None,
            observed: None,
            status: None,
            warming: None,
            log_failed: None,
            trouble: None,
            joined: false,
        }
    }
    fn restarted(&mut self, epoch: u64, end: u64, outbox: &mut Outbox) {
        self.cursor = lh_core::projection::Follow {
            log: end,
            ..Default::default()
        };
        self.trouble = None;
        self.ended = None;
        outbox.post(Message::Replayed(epoch));
    }
    /// An older status in the same source must wait, but a validated new source cannot grow through
    /// an unrelated seed's byte offset. It releases that FIFO epoch before Resync, so the
    /// foreground cannot suppress it.
    fn resume_replay(
        &mut self,
        at: ReplayAt,
        seen: Option<u64>,
        revision: [u64; 2],
        end: u64,
        outbox: &mut Outbox,
    ) -> ReplayState {
        if revision != at.revision || end < at.end {
            self.restarted(at.epoch, end, outbox);
            outbox.post(Message::Resync);
            ReplayState::Replaced
        } else if seen.unwrap_or(0) < at.end || seen.is_some_and(|seen| seen > end) {
            ReplayState::Waiting
        } else {
            self.restarted(at.epoch, at.end, outbox);
            ReplayState::Current
        }
    }
    fn follow(
        &mut self,
        outbox: &mut Outbox,
        client: &Client,
        status: &lh_host::client::Status,
    ) -> Result<()> {
        use lh_core::projection::Item;
        loop {
            if self
                .replay
                .as_ref()
                .is_some_and(|replay| lock(replay).is_some())
            {
                return Ok(());
            }
            let followed = match client.follow(self.cursor, status.seen.unwrap_or(0)) {
                Answer::Done(followed) => followed,
                // The log no longer goes on from what was read: the view
                // rereads it whole, and so does this reader.
                Answer::Stale(_) => {
                    self.cursor = lh_core::projection::Follow {
                        log: status.seen.unwrap_or(0),
                        ..Default::default()
                    };
                    outbox.post(Message::Resync);
                    return Ok(());
                }
                Answer::Fatal(error) if error.name() == "SessionChanged" => {
                    self.cursor = lh_core::projection::Follow {
                        log: status.seen.unwrap_or(0),
                        ..Default::default()
                    };
                    outbox.post(Message::Resync);
                    return Ok(());
                }
                // A line this reader cannot pass: the view rereads the log whole. One report for
                // this place, so a log that stays damaged is not announced every tick.
                Answer::Fatal(_) => {
                    if self.trouble != Some(self.cursor.log) {
                        self.trouble = Some(self.cursor.log);
                        outbox.post(Message::Resync);
                    }
                    return Ok(());
                }
            };
            self.trouble = None;
            let mut last = self.cursor.log;
            self.cursor = followed.cursor;
            for item in followed.items {
                let (seen, bytes) = match item {
                    Item::Record { end, record } => {
                        let bytes = end.saturating_sub(last) as usize;
                        last = end;
                        let seen = Seen {
                            log_end: Some(end),
                            position: None,
                            event: Event::Record(record),
                        };
                        (seen, bytes)
                    }
                    Item::Live { at, position, live } => {
                        let bytes = match &live {
                            lh_core::live::Kind::Delta { content, .. } => content.len(),
                            _ => 0,
                        };
                        let seen = Seen {
                            log_end: Some(at),
                            position: Some(position),
                            event: live.event(),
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
    /// Reads the children's spending, and what each running child is doing, here rather than on the
    /// UI thread.
    fn children(&mut self, outbox: &mut Outbox, stop: &Flag, client: &Client) {
        let snapshot = self.spending.update(stop, |parts| {
            if parts.is_empty() {
                client.facts().settled()
            } else {
                client.child_facts(parts).settled()
            }
        });
        let mut agents: Vec<_> = snapshot
            .agents
            .into_iter()
            .map(|agent| agent_row(&self.clock, &self.sessions, agent))
            .collect();
        agents.sort_by(|a, b| b.busy.cmp(&a.busy).then_with(|| a.name.cmp(&b.name)));
        let spent = (snapshot.total, agents);
        if self.spent.as_ref() != Some(&spent) {
            self.spent = Some(spent.clone());
            outbox.post(Message::Spending(spent.0, spent.1));
        }
        self.discovering = snapshot.more;
    }
    /// Delivers the memory-only warnings a serialized Client observation consumed, before rejecting
    /// a status or attempting fallible reads: normal status publication must not send the same
    /// warnings again.
    fn warnings(outbox: &mut Outbox, warnings: &mut Vec<(u64, String)>) -> Result<()> {
        if warnings.is_empty() {
            return Ok(());
        }
        for (_, content) in std::mem::take(warnings) {
            outbox.post(Message::Event(Seen {
                log_end: None,
                position: None,
                event: Event::Warning { content },
            }));
        }
        outbox.send()?;
        outbox.wake.poke();
        Ok(())
    }
    fn publish(
        &mut self,
        outbox: &mut Outbox,
        mut status: lh_host::client::Status,
        at: WatchAt,
    ) -> Result<()> {
        // Post it when it changes, not every tick: a view that is told the
        // same busy state again has nothing to apply.
        let current = (status.busy, at);
        if self.observed != Some(current) {
            outbox.post(Message::Observed(current.0, at.admitted, at.epoch));
            self.observed = Some(current);
        }
        let mut phase = status.status.clone();
        if let Some(phase) = &mut phase {
            phase.phase_elapsed_ms = 0;
            phase.turn_elapsed_ms = 0;
            if let Some(retry) = &mut phase.retry {
                retry.in_ms = 0;
            }
        }
        if self.status != phase {
            outbox.post(Message::Status(status.status.clone()));
            self.status = phase;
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
        Self::warnings(outbox, &mut status.warnings)?;
        let current = (status.queued, at.admitted);
        if self.pending.as_ref() != Some(&current) {
            outbox.post(Message::Pending(current.0.clone(), current.1));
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
            // An end older than this view is no news, but its own admitted
            // run may end before the reader first asks: that end is.
            let own = status.ended.as_ref().map(|ended| ended.run);
            self.ended = (status.failure.as_ref())
                .map(|failure| failure.run)
                .filter(|run| own != Some(*run));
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

/// Keeps full local queue text only while the authority still holds its exact receipt, or while
/// the snapshot predates that admission. Repeated identical prompts are separate receipts, and
/// matching their text never removes one.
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
    use super::super::{Ui, state::Action, terminal};
    use super::*;
    use lh_runtime::testing::start;
    use lh_testkit::{HANG, Peer, TempDir, call, chat, response, tempdir, until};
    use serde_json::{Value, json};
    use std::io::Write;
    fn outbox() -> (Outbox, Receiver<Vec<Message>>) {
        let (channel, receiver) = mpsc::sync_channel(8);
        (Outbox::new(channel, Wake::new().unwrap()), receiver)
    }
    fn fresh(revision: [u64; 2], end: u64) -> (Replay, ReplayAt) {
        let mut replay = Replay::default();
        replay.request(revision, end);
        let at = replay.requested.lock().unwrap().unwrap();
        (replay, at)
    }
    fn sent(sender: &mut Outbox, receiver: &Receiver<Vec<Message>>) -> Vec<Message> {
        sender.send().unwrap();
        receiver.try_iter().flatten().collect()
    }
    fn kept(replay: &mut Replay, messages: Vec<Message>) -> Vec<Message> {
        messages
            .into_iter()
            .filter_map(|m| replay.take(m))
            .collect()
    }
    /// The text of the one warning among `messages`, if that is all they hold.
    fn lone(messages: &[Message]) -> Option<&str> {
        match messages {
            [
                Message::Event(Seen {
                    log_end: None,
                    position: None,
                    event: Event::Warning { content },
                }),
            ] => Some(content),
            _ => None,
        }
    }
    fn warnings(messages: &[Message]) -> Vec<&str> {
        (messages.iter())
            .filter_map(|message| match message {
                Message::Event(Seen {
                    event: Event::Warning { content },
                    ..
                }) => Some(content.as_str()),
                _ => None,
            })
            .collect()
    }
    /// A value read from this JSON.
    macro_rules! de {
        ($($json:tt)+) => { serde_json::from_value(json!($($json)+)).unwrap() };
    }
    fn text(content: &str, log_end: Option<u64>) -> Message {
        let (content, position) = (content.into(), None);
        let event = Event::Text { content };
        Message::Event(Seen {
            log_end,
            position,
            event,
        })
    }
    fn receipt(client: &str, id: u64) -> runtime::Receipt {
        de!({"input": 0, "client": client, "id": id})
    }
    fn admit(launches: &Launches, receipt: Option<runtime::Receipt>, run: u64, queued: bool) {
        launches
            .accepted(&de!({"receipt": receipt, "run": run, "queued": queued, "log_end": null}));
    }
    fn files(end: u64) -> Files {
        Files::new(Path::new("."), Path::new("."), end, Clock::test(None))
    }
    fn publish(files: &mut Files, sender: &mut Outbox, status: Status) {
        files.publish(sender, status, WatchAt::default()).unwrap();
    }
    type Status = lh_host::client::Status;
    fn status(busy: Option<u64>, questions: Vec<Question>) -> Status {
        let warming = lh_core::warming::Status::default();
        de!({"incarnation": "incarnation", "warming": warming, "busy": busy, "seen": 10,
            "queued": [], "questions": questions, "returned": [], "failure": null,
            "ended": null, "warnings": [], "log_failed": false})
    }
    /// A status that holds work and a warning, but whose replay is stale.
    fn rejected(seen: Option<u64>, warning: (u64, &str)) -> Status {
        let mut rejected = status(Some(17), Vec::new());
        rejected.seen = seen;
        rejected.queued = vec![receipt("obsolete", 23)];
        rejected.warnings = vec![(warning.0, warning.1.into())];
        rejected
    }
    fn question(id: u64, run: u64, call: &str) -> Question {
        let mut question = Question::new(id, run, call.into(), "ask".into());
        question.call = "true".into();
        question
    }
    fn yes() -> Input {
        Input::Key(lh_core::keys::Key::new(Code::Char('y')))
    }
    struct Shared(#[allow(dead_code)] TempDir, Config, PathBuf, PathBuf, Clock);
    impl Shared {
        fn new(fields: Value) -> Self {
            let tmp = tempdir();
            let path = tmp.path().join("config.json");
            lh_testkit::write(&path, lh_testkit::config(fields));
            let mut cfg = Config::load(&path, None).unwrap();
            cfg.shell = Some(vec!["/bin/sh".into(), "-c".into()].try_into().unwrap());
            let sessions = tmp.path().join("sessions");
            lh_host::file::create_dir(&sessions).unwrap();
            let (session, clock) = (sessions.join("shared"), Clock::test(None));
            Self(tmp, cfg, sessions, session, clock)
        }
        fn offline() -> Self {
            Self::new(json!({"endpoint": "http://127.0.0.1:1", "model": "fixture",
                "allow_http": true}))
        }
        fn worker(&self) -> Worker {
            let Self(_, c, all, one, clock) = self;
            let wake = Wake::new().unwrap();
            Worker::connect(c, one, all, Some(0), None, clock.clone(), wake).unwrap()
        }
        fn client(&self) -> Client {
            let Self(_, c, all, one, clock) = self;
            Client::open(c, one, all, None, clock.clone(), START).unwrap()
        }
        fn ui(&self) -> Ui<'_> {
            let Self(_, c, all, _, clock) = self;
            Ui::new(c.clone(), &c.path, all, clock.clone()).unwrap()
        }
    }
    #[test]
    fn receiptless_launch_rejects_delayed_watch_without_erasing_foreground_run() {
        let shared = Shared::offline();
        let client = shared.client();
        let watcher = client.clone();
        let foreground = Mutex::new(client);
        let launches = Launches::default();
        admit(&launches, Some(receipt("own", 41)), 77, false);
        let before = launches.capture();
        // Worker::start records this same successful, receipt-less admission.
        admit(&launches, None, 88, false);
        assert_eq!(launches.capture().admitted, before.admitted);
        assert_eq!(launches.capture().epoch, before.epoch + 1);
        let current = launches.capture();
        let watch = |client: &Client, status: &mut Status, at| {
            let foreground = foreground.lock().unwrap();
            let watched = observe_watch(&foreground, client, status, &launches, Some(at));
            (watched.is_ok(), foreground.current_run())
        };
        let mut accepted = status(Some(88), Vec::new());
        accepted.incarnation = watcher.incarnation.clone();
        assert_eq!(watch(&watcher, &mut accepted, current), (true, Some(88)));
        let mut obsolete = status(None, Vec::new());
        obsolete.incarnation = watcher.incarnation.clone();
        let delayed = || vec![(11, "delayed native warning é".into())];
        obsolete.warnings = delayed();
        assert_eq!(watch(&watcher, &mut obsolete, before), (true, Some(88)));
        let (mut sender, receiver) = outbox();
        assert!(
            foreground.try_lock().is_ok(),
            "delivery is outside the Client mutex"
        );
        Files::warnings(&mut sender, &mut obsolete.warnings).unwrap();
        let delivered = receiver.try_recv().unwrap();
        assert_eq!(warnings(&delivered), ["delayed native warning é"]);
        assert_eq!(delivered.len(), 1);
        obsolete.warnings = delayed();
        assert_eq!(watch(&watcher, &mut obsolete, before), (true, Some(88)));
        assert!(obsolete.warnings.is_empty());
        // Matching incarnation alone is insufficient: a different attached
        // view must not contribute either warnings or run state.
        let other = shared.client();
        assert_eq!(other.incarnation, watcher.incarnation);
        obsolete.warnings = vec![(12, "wrong attachment".into())];
        assert_eq!(watch(&other, &mut obsolete, current), (false, Some(88)));
        assert_eq!(obsolete.warnings.len(), 1);
        obsolete.incarnation = "replaced-authority".into();
        assert_eq!(watch(&watcher, &mut obsolete, current), (false, Some(88)));
        accepted.busy = Some(99);
        assert_eq!(watch(&watcher, &mut accepted, current), (true, Some(99)));
    }

    #[test]
    fn queued_observations_use_launch_epoch_without_rebasing_pending_receipts() {
        let launches = Launches::default();
        admit(&launches, Some(receipt("own", 900)), 77, false);
        let before = launches.capture();
        let mut files = files(10);
        let (mut sender, receiver) = outbox();
        let mut observed = |files: &mut Files, status, at| {
            files.publish(&mut sender, status, at).unwrap();
            let sent = sent(&mut sender, &receiver).into_iter();
            sent.into_iter()
                .find(|message| matches!(message, Message::Observed(..)))
                .unwrap()
        };
        let idle = observed(&mut files, status(None, Vec::new()), before);
        // This idle answer was already queued before a successful control.
        admit(&launches, None, 88, false);
        let control = launches.capture();
        assert_eq!((control.admitted, control.epoch), (900, before.epoch + 1));
        assert!(!launches.current(before.epoch));
        assert!(
            launches.take(idle).is_none(),
            "never deliver stale idle to the view"
        );
        let busy = observed(&mut files, status(Some(88), Vec::new()), control);
        let queued = receipt("own", 901);
        admit(&launches, Some(queued.clone()), 88, true);
        let after = launches.capture();
        assert_eq!((after.admitted, after.epoch), (901, control.epoch + 1));
        let new = "same-run queueing is a new launch too";
        assert!(launches.take(busy).is_none(), "{new}");
        let mut update = status(Some(88), Vec::new());
        update.queued.push(queued.clone());
        files.publish(&mut sender, update, after).unwrap();
        let (mut observed, mut pending_seen) = (false, false);
        for message in sent(&mut sender, &receiver) {
            match launches.take(message) {
                Some(Message::Observed(Some(88), through, epoch)) => {
                    assert_eq!((through, epoch), (901, after.epoch));
                    observed = true;
                }
                Some(Message::Pending(receipts, through)) => {
                    assert_eq!(receipts.as_slice(), std::slice::from_ref(&queued));
                    assert_eq!(through, 901);
                    pending_seen = true;
                }
                _ => {}
            }
        }
        assert!(observed && pending_seen);
        let mut bodies = BTreeMap::from([
            (901, (queued.clone(), "queued body".into())),
            (902, (receipt("own", 902), "later body".into())),
        ]);
        let both = ["queued body", "later body"];
        assert_eq!(pending(&mut bodies, &[], control.admitted), both);
        assert_eq!(pending(&mut bodies, &[queued], after.admitted), both);
        assert_eq!(pending(&mut bodies, &[], after.admitted), ["later body"]);
        assert!(
            bodies.len() == 1 && bodies.contains_key(&902),
            "an older snapshot cannot erase a newer body"
        );
    }

    #[test]
    fn receiptless_completion_publishes_idle_in_the_new_launch_epoch() {
        let launches = Launches::default();
        let mut files = files(10);
        let (mut sender, receiver) = outbox();
        let (idle, at) = (|| status(None, Vec::new()), || launches.capture());
        files.publish(&mut sender, idle(), at()).unwrap();
        sent(&mut sender, &receiver);
        admit(&launches, None, 88, false);
        // Even if the control finishes before its first watch, idle must be
        // published again: the foreground still targets its accepted run.
        files.publish(&mut sender, idle(), at()).unwrap();
        let messages = sent(&mut sender, &receiver);
        assert!(matches!(&messages[..], [Message::Observed(None, 0, 1)]));
        let taken = launches.take(messages.into_iter().next().unwrap());
        assert!(matches!(taken, Some(Message::Observed(None, 0, 1))));
    }

    #[test]
    fn replay_fifo_barrier_rejects_old_live_batches_and_stale_replay_epochs() {
        let mut replay = Replay::default();
        replay.request([7, 9], 37);
        let first = replay.epoch;
        assert!(replay.take(text("old queued delta", Some(37))).is_none());
        replay.request([7, 9], 37);
        let current = replay.epoch;
        assert_ne!(first, current);
        assert!(replay.take(Message::Replayed(first)).is_none());
        let old = text("still from the old reader round", Some(37));
        assert!(replay.take(old).is_none());
        assert!(replay.take(Message::Replayed(current)).is_none());
        let fresh = replay.take(text("full fresh live replay", Some(37)));
        assert!(
            matches!(fresh, Some(Message::Event(Seen { event: Event::Text { content },
                log_end: Some(37), .. })) if content == "full fresh live replay"),
            "fresh live batch"
        );
        let one = replay.requested.lock().unwrap().unwrap();
        assert_eq!(
            (one.epoch, one.revision, one.end),
            (current, [7, 9], 37),
            "one bounded pending request"
        );
    }
    #[test]
    fn validated_replacement_releases_the_obsolete_barrier_before_resync() {
        // Literal source identities and byte ends, independent of file/owner
        // helpers. Equal or larger unrelated files are not the captured source
        // either; a smaller validated end must never wait for byte 4096.
        for (revision, end) in [([8, 3], 128), ([8, 3], 4096), ([8, 3], 8192), ([7, 4], 128)] {
            let (mut replay, at) = fresh([7, 3], 4096);
            let mut files = files(4096);
            let (mut sender, receiver) = outbox();
            sender.post(text("obsolete queued text", Some(4096)));
            let state = files.resume_replay(at, Some(end), revision, end, &mut sender);
            assert_eq!(state, ReplayState::Replaced);
            assert_eq!(files.cursor.log, end);
            let messages = sent(&mut sender, &receiver);
            assert!(
                matches!(&messages[..], [Message::Event(_), Message::Replayed(epoch),
                Message::Resync] if *epoch == at.epoch)
            );
            let accepted = kept(&mut replay, messages);
            assert!(matches!(accepted.as_slice(), [Message::Resync]));
            assert_eq!(replay.waiting, None);
        }
    }
    #[test]
    fn delayed_same_source_status_keeps_fifo_protection_until_the_captured_end() {
        let (mut replay, at) = fresh([7, 3], 37);
        let mut files = files(12);
        let (mut sender, receiver) = outbox();
        // Missing/older statuses and an unrelated queued offset beyond the
        // validated end must all leave the foreground fence intact.
        for seen in [None, Some(12), Some(73)] {
            let state = files.resume_replay(at, seen, [7, 3], 49, &mut sender);
            assert_eq!(state, ReplayState::Waiting);
            assert!(sent(&mut sender, &receiver).is_empty());
            assert_eq!(files.cursor.log, 12);
            assert_eq!(replay.waiting, Some(at.epoch));
            assert!(replay.take(text("old queued delta", Some(37))).is_none());
        }
        let state = files.resume_replay(at, Some(49), [7, 3], 49, &mut sender);
        assert_eq!(state, ReplayState::Current);
        assert_eq!(files.cursor.log, 37, "do not skip bytes 37..49");
        sender.post(text("fresh suffix é", Some(37)));
        let accepted = kept(&mut replay, sent(&mut sender, &receiver));
        assert!(
            matches!(&accepted[..], [Message::Event(Seen { event: Event::Text { content },
            .. })] if content == "fresh suffix é")
        );
        assert_eq!(replay.waiting, None);
    }
    #[test]
    fn replacement_resync_cannot_release_a_newer_foreground_replay() {
        let (mut replay, obsolete) = fresh([7, 3], 4096);
        let mut files = files(4096);
        let (mut sender, receiver) = outbox();
        let state = files.resume_replay(obsolete, Some(128), [8, 0], 128, &mut sender);
        assert_eq!(state, ReplayState::Replaced);
        replay.request([8, 0], 128);
        let current = replay.requested.lock().unwrap().unwrap();
        assert!(kept(&mut replay, sent(&mut sender, &receiver)).is_empty());
        assert_eq!(replay.waiting, Some(current.epoch));
        let state = files.resume_replay(current, Some(128), [8, 0], 128, &mut sender);
        assert_eq!(state, ReplayState::Current);
        assert!(kept(&mut replay, sent(&mut sender, &receiver)).is_empty());
        assert_eq!(replay.waiting, None);
    }
    #[test]
    fn status_ages_do_not_create_poll_feedback_and_transitions_reach_the_view() {
        let mut files = files(10);
        let (mut sender, receiver) = outbox();
        let clock = Clock::test(None);
        let ledger = lh_core::status::Ledger::new(7, clock.moment(), clock.wall_ms());
        let mut update = status(Some(7), Vec::new());
        update.status = Some(ledger.snapshot(clock.moment()));
        publish(&mut files, &mut sender, update.clone());
        let first = sent(&mut sender, &receiver);
        assert!(
            first
                .iter()
                .any(|message| matches!(message, Message::Status(Some(_))))
        );
        clock.advance(Duration::from_millis(50));
        update.status = Some(ledger.snapshot(clock.moment()));
        publish(&mut files, &mut sender, update.clone());
        assert!(sent(&mut sender, &receiver).is_empty());
        update.status.as_mut().unwrap().phase = lh_core::status::Phase::Requested;
        publish(&mut files, &mut sender, update);
        assert!(
            matches!(sent(&mut sender, &receiver).as_slice(), [Message::Status(Some(status))]
            if status.phase == lh_core::status::Phase::Requested)
        );
    }

    #[test]
    fn idle_warming_status_changes_are_delivered_once_without_log_activity() {
        let mut files = files(10);
        let (mut sender, receiver) = outbox();
        publish(&mut files, &mut sender, status(None, Vec::new()));
        sent(&mut sender, &receiver);
        let mut update = status(None, Vec::new());
        let warming = &mut update.warming;
        (warming.reason, warming.next_at_ms, warming.decision) = (None, None, None);
        warming.state = lh_core::warming::State::Refreshing;
        publish(&mut files, &mut sender, update.clone());
        let messages = sent(&mut sender, &receiver);
        let warming = &update.warming;
        assert!(matches!(messages.as_slice(), [Message::Warming(w)] if w == warming));
        publish(&mut files, &mut sender, update);
        assert!(sent(&mut sender, &receiver).is_empty());
    }

    #[test]
    fn a_first_status_reports_only_this_views_own_end() {
        let end = |run: u64| -> runtime::Failure {
            de!({"run": run, "recorded": true, "done": null, "outcome": null,
                "error": null, "diagnostic": null})
        };
        let finished = |messages: Vec<Message>| -> Vec<u64> {
            (messages.into_iter())
                .filter_map(|message| match message {
                    Message::Finished(failure) => Some(failure.run),
                    _ => None,
                })
                .collect()
        };
        let (mut sender, receiver) = outbox();
        let mut old = files(10);
        let mut joined = status(None, Vec::new());
        joined.failure = Some(end(1));
        publish(&mut old, &mut sender, joined.clone());
        assert!(finished(sent(&mut sender, &receiver)).is_empty());
        // The turn this view admitted ended before its reader first asked.
        let mut own = files(10);
        joined.ended = Some(end(1));
        publish(&mut own, &mut sender, joined.clone());
        assert_eq!(finished(sent(&mut sender, &receiver)), [1]);
        publish(&mut own, &mut sender, joined);
        assert!(finished(sent(&mut sender, &receiver)).is_empty());
    }
    #[test]
    fn a_new_runs_observation_precedes_its_approval() {
        let mut files = files(10);
        let asked = question(1, 2, "new");
        let (mut sender, receiver) = outbox();
        let busy = status(Some(2), vec![asked.clone()]);
        publish(&mut files, &mut sender, busy);
        let mut messages = sent(&mut sender, &receiver).into_iter();
        let observed = messages.next();
        assert!(matches!(observed, Some(Message::Observed(Some(2), 0, 0))));
        let Some(Message::Approval(question)) = messages.next() else {
            panic!("missing question");
        };
        let clock = Clock::test(None);
        let now = clock.now();
        let (meta, host) = Default::default();
        let mut state = State::new(meta, host, clock);
        state.ask_display(question, now);
        state.frame(80, 24);
        let presentation = state.view.presentation();
        assert!(
            presentation.is_some(),
            "the native frame captured the question"
        );
        state.view.presented(presentation);
        let answer = state.answer(&yes(), now + Duration::from_secs(1));
        assert!(matches!(answer, Action::Answer { run: 2, id: 1, .. }));
        publish(&mut files, &mut sender, status(Some(2), vec![asked]));
        let messages = sent(&mut sender, &receiver);
        assert!(
            !(messages.iter().any(|m| matches!(m, Message::Approval(_)))),
            "a later snapshot must not resurrect the dismissed question"
        );
    }
    #[test]
    fn a_prompt_whose_answer_was_lost_may_have_been_sent() {
        use lh_core::record::{Outcome, Record};
        use std::io::Read;
        let reply = response(&chat(None));
        let peer = Peer::serve(2, move |_, stream| {
            let _ = stream.write_all(&reply);
        });
        let shared = Shared::new(json!({"endpoint": peer.url, "model": "fixture",
            "allow_http": true}));
        let mut ui = shared.ui();
        let worker = shared.worker();
        let observer = shared.client();
        {
            let client = worker.client.lock().unwrap();
            client.lose_next_admission_reply();
            // An unrelated command must not consume the admission-only fault.
            client.status(false).unwrap();
        }
        ui.worker = Some(worker);
        let send = Action::Send("only once".into());
        assert!(!ui.act(send, &mut terminal::tests::undrawn()).unwrap());
        assert_eq!(ui.state.message, Error::RUNTIME_AMBIGUOUS);
        // The text stays, but the view does not claim the runtime never
        // took it.
        assert_eq!(ui.state.prompt.text, "only once");
        let shown: Vec<String> = ui.state.take().iter().map(|line| line.text()).collect();
        let sent = "may have been sent; check the transcript";
        assert!(shown.iter().any(|line| line.contains(sent)), "{shown:?}");
        assert!(!shown.iter().any(|line| line.contains("the prompt is back")));
        // Keep accepting unexpected attempts until authoritative idle follows
        // the final Done and native effect cleanup, not merely the HTTP reply.
        let (mut since, mut status) = observer.watch(0, false).unwrap();
        while status.busy.is_some() {
            let previous = since;
            (since, status) = observer.watch(since, false).unwrap();
            assert!(since > previous, "the work did not advance the watch");
        }
        assert!(status.queued.is_empty());
        let completed = status.failure.expect("the admitted work completed");
        assert!(completed.recorded, "completion has a durable Done");
        assert_eq!(completed.result().unwrap(), Outcome::Completed);
        assert_eq!(peer.stop().len(), 1, "no duplicate provider attempt");
        // Capture the final owner-applied prefix only after work completed.
        // The real receipt followed a synced Accepted; it must occur once.
        let end = observer.facts().settled().unwrap().end;
        let mut log = String::new();
        let file = std::fs::File::open(shared.3.join(session::LOG)).unwrap();
        file.take(end).read_to_string(&mut log).unwrap();
        assert_eq!(log.len() as u64, end);
        let accepted: Vec<_> = (log.lines().skip(1))
            .filter_map(|line| match serde_json::from_str::<Record>(line).unwrap() {
                Record::Accepted { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(accepted, ["only once"], "no loss or automatic resubmission");
    }
    #[test]
    fn a_delayed_answer_never_presents_its_successor() {
        let shared = Shared::offline();
        let clock = shared.4.clone();
        let mut ui = shared.ui();
        ui.worker = Some(shared.worker());
        for id in 1..=2 {
            ui.state
                .ask_display(question(id, 1, &format!("call-{id}")), clock.now());
        }
        let present = |ui: &mut Ui<'_>, why: &str| {
            ui.state.frame(80, 24);
            let presentation = ui.state.view.presentation();
            assert!(presentation.is_some(), "{why}");
            ui.state.view.presented(presentation);
        };
        present(&mut ui, "the native frame captured the first question");
        let action = ui.state.answer(&yes(), clock.now());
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
            // Time passing is never presentation, even during a blocked send.
            clock.advance(Duration::from_millis(600));
            drop(held);
            answered.join().unwrap()
        });
        assert_eq!(ui.state.message, "ApprovalClosed");
        assert_eq!(
            ui.state.answer(&yes(), clock.now()),
            Action::None,
            "input buffered during the blocked answer cannot approve its successor"
        );
        clock.advance(Duration::from_secs(60));
        assert_eq!(ui.state.answer(&yes(), clock.now()), Action::None);
        ui.state.resolved(1, 1, clock.now());
        assert_eq!(ui.state.answer(&yes(), clock.now()), Action::None);
        present(&mut ui, "the successor needs its own native frame");
        let choice = Approval::AllowOnce;
        let second = Action::Answer {
            run: 1,
            id: 2,
            choice,
        };
        assert_eq!(ui.state.answer(&yes(), clock.now()), second);
    }

    /// Reads what the worker posts, never applying it, until `done`: this is about
    /// what transport progress alone may change. The run it last observed goes in
    /// `named`.
    fn read(
        worker: &mut Worker,
        named: &mut Option<u64>,
        mut done: impl FnMut(&Option<u64>) -> bool,
    ) {
        let end = Instant::now() + HANG;
        loop {
            while let Ok(message) = worker.next() {
                if let Message::Observed(run, ..) = message {
                    *named = run;
                }
            }
            if done(named) {
                return;
            }
            assert!(Instant::now() < end);
            thread::yield_now();
        }
    }
    #[test]
    fn a_poll_before_foreground_application_cannot_cancel_or_submit_to_a_successor() {
        let called = |id| response(&chat(Some(json!([call(0, id, "true")]))));
        let replies = vec![called("first"), response(&chat(None)), called("successor")];
        let peer = Peer::start(replies);
        let shared = Shared::new(json!({"endpoint": peer.url, "model": "fixture", "policy": {}}));
        let (cfg, mut worker) = (&shared.1, shared.worker());
        worker.submit(cfg, "first visible work", Some(0)).unwrap();
        let first = worker.run().unwrap();
        let other = shared.client();
        let (mut named, mut asked) = (None, None);
        let questions = || other.status(true).unwrap().questions;
        read(&mut worker, &mut named, |_| {
            asked = questions().into_iter().next();
            asked.is_some()
        });
        let asked = asked.unwrap();
        assert_eq!(asked.run, first);
        assert!(other.answer(first, asked.id, Approval::Deny).unwrap());
        let idle = || other.status(true).unwrap().busy.is_none();
        read(&mut worker, &mut named, |_| idle());
        let successor = start(&other, Task::Prompt("undisplayed successor".into()), None).unwrap();
        let asks = |run| questions().iter().any(|q| q.run == run);
        read(&mut worker, &mut named, |named| {
            *named == Some(successor.run) && asks(successor.run)
        });
        let late = worker.answer(first, asked.id, Approval::AllowOnce);
        assert_eq!(late.unwrap_err().name(), "ApprovalClosed");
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
        assert!(other.status(true).unwrap().busy == Some(successor.run) && asks(successor.run));
        let delayed = worker.submit(cfg, "delayed input", None);
        assert_eq!(delayed.unwrap_err().name(), "RuntimeChanged");
        assert!(
            other.status(true).unwrap().queued.is_empty(),
            "delayed input was not queued into the successor"
        );
        worker.cancelled.store(true, Ordering::Relaxed); // a preceding run's accepted cancel
        worker.observe(Some(successor.run), worker.launches.capture().epoch);
        assert!(
            !worker.stopped(),
            "a new observed run can show its own approvals"
        );
        assert_eq!(worker.run(), Some(successor.run));
        assert_eq!(worker.stop().unwrap(), Some(Stop::Stopped));
        read(&mut worker, &mut named, |_| idle());
        drop((worker, other));
        assert_eq!(peer.finish().len(), 3);
    }

    #[test]
    fn an_idle_view_takes_no_watch_answer_without_a_change() {
        let shared = Shared::offline();
        let mut worker = shared.worker();
        let other = shared.client();
        let ticket = worker.fresh().unwrap();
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
    }
    #[test]
    fn an_epoch_changed_watch_delivers_warnings_but_not_obsolete_rows_or_controls() {
        let mut replay = Replay::default();
        let before = *replay.requested.lock().unwrap();
        let (mut sender, receiver) = outbox();
        sender.post(text("obsolete queued text", Some(4096)));
        // The foreground installed this seed while the watch was in flight.
        replay.request([7, 3], 4096);
        let mut rejected = rejected(Some(4096), (7, "epoch warning é"));
        Files::warnings(&mut sender, &mut rejected.warnings).unwrap();
        assert_ne!(*replay.requested.lock().unwrap(), before);
        assert!(rejected.warnings.is_empty());
        // Delivery must not depend on another watch, Facts reply or file read.
        let delivered = receiver.try_recv().expect("warnings must already be sent");
        assert_eq!(lone(&kept(&mut replay, delivered)), Some("epoch warning é"));
        assert_eq!(replay.waiting, Some(replay.epoch));
        assert!(receiver.try_recv().is_err());
    }
    #[test]
    fn superseded_facts_preserves_warnings_without_releasing_the_new_replay() {
        let (mut replay, obsolete) = fresh([7, 3], 4096);
        let (mut sender, receiver) = outbox();
        let mut rejected = rejected(Some(10), (8, "Facts warning é"));
        Files::warnings(&mut sender, &mut rejected.warnings).unwrap();
        // A newer request supersedes the one whose Facts are still in flight.
        replay.request([8, 0], 128);
        let current = replay.requested.lock().unwrap().unwrap();
        assert_ne!(current, obsolete);
        let delivered = receiver
            .try_recv()
            .expect("warnings must not wait for Facts");
        assert_eq!(lone(&kept(&mut replay, delivered)), Some("Facts warning é"));
        // Even an already queued old barrier cannot release the successor.
        assert!(replay.take(Message::Replayed(obsolete.epoch)).is_none());
        assert!(replay.take(Message::Resync).is_none());
        assert_eq!(replay.waiting, Some(current.epoch));
        assert_eq!(*replay.requested.lock().unwrap(), Some(current));
        Files::warnings(&mut sender, &mut rejected.warnings).unwrap();
        assert!(
            receiver.try_recv().is_err(),
            "the same reply is drained once"
        );
    }
    #[test]
    fn replaced_and_delayed_statuses_deliver_warnings_before_replay_rejection() {
        for (revision, end, seen, expected) in [
            ([8, 0], 128, Some(128), ReplayState::Replaced),
            ([7, 3], 128, Some(128), ReplayState::Replaced),
            ([7, 3], 8192, None, ReplayState::Waiting),
            ([7, 3], 8192, Some(128), ReplayState::Waiting),
            ([7, 3], 8192, Some(9000), ReplayState::Waiting),
        ] {
            let (mut replay, at) = fresh([7, 3], 4096);
            let mut files = files(4096);
            let (mut sender, receiver) = outbox();
            let mut rejected = rejected(seen, (9, "rejected warning é"));
            Files::warnings(&mut sender, &mut rejected.warnings).unwrap();
            let delivered = receiver
                .try_recv()
                .expect("warnings must already be sent before source validation");
            assert_eq!(
                lone(&kept(&mut replay, delivered)),
                Some("rejected warning é")
            );
            let state = files.resume_replay(at, seen, revision, end, &mut sender);
            assert_eq!(state, expected);
            Files::warnings(&mut sender, &mut rejected.warnings).unwrap();
            let messages = sent(&mut sender, &receiver);
            if expected == ReplayState::Waiting {
                assert!(messages.is_empty());
                assert_eq!(files.cursor.log, 4096);
                assert_eq!(replay.waiting, Some(at.epoch));
                continue;
            }
            assert!(
                matches!(&messages[..], [Message::Replayed(e), Message::Resync]
                if *e == at.epoch)
            );
            assert_eq!(files.cursor.log, end);
            let accepted = kept(&mut replay, messages);
            assert!(matches!(accepted.as_slice(), [Message::Resync]));
            assert_eq!(replay.waiting, None);
        }
    }
    #[test]
    fn a_warning_reaches_the_view_once_by_its_sequence_not_its_text() {
        let mut files = files(10);
        let (mut sender, receiver) = outbox();
        let warned = |sequence: u64, text: &str| {
            let mut warned = status(None, Vec::new());
            warned.warnings = vec![(sequence, text.into())];
            warned
        };
        // The authority hands a warning over once, from its memory: no file
        // holds it and no replay carries it.
        publish(&mut files, &mut sender, warned(1, "old HTTP warning"));
        publish(&mut files, &mut sender, status(None, Vec::new()));
        let messages = sent(&mut sender, &receiver);
        assert_eq!(warnings(&messages), ["old HTTP warning"]);
        let events = messages.iter().filter(|m| matches!(m, Message::Event(_)));
        assert_eq!(events.count(), 1);
        // Early delivery and normal publication share one drain.
        let mut early = warned(7, "same warning é");
        Files::warnings(&mut sender, &mut early.warnings).unwrap();
        assert!(early.warnings.is_empty());
        // The ordinary path still publishes the rest of this same status.
        publish(&mut files, &mut sender, early);
        publish(&mut files, &mut sender, status(None, Vec::new()));
        assert_eq!(warnings(&sent(&mut sender, &receiver)), ["same warning é"]);
        // Client's sequence cursor, not warning text, defines what is new.
        publish(&mut files, &mut sender, warned(8, "same warning é"));
        publish(&mut files, &mut sender, status(None, Vec::new()));
        assert_eq!(lone(&sent(&mut sender, &receiver)), Some("same warning é"));
    }
    #[test]
    fn a_childs_start_is_timed_on_this_views_clock_not_on_the_wall_clock() {
        let clock = Clock::test(None);
        clock.advance(Duration::from_secs(90));
        let agent = session::spending::Agent {
            status: None,
            name: "parent/review".into(),
            path: PathBuf::from("/sessions/parent/agents/review"),
            busy: Some(true),
            activity: Some("working"),
            started_ms: Some(lh_host::clock::TEST_START_MS + 30_000),
        };
        let child = agent_row(&clock, Path::new("/sessions"), agent);
        assert_eq!(child.id, "parent/review");
        assert_eq!(child.name, "review");
        assert!(child.busy);
        assert_eq!(
            child.since.map(|since| clock.elapsed(since)),
            Some(Duration::from_secs(60)),
            "the child has run a minute on this view's clock"
        );
    }
    #[test]
    fn pending_snapshots_distinguish_identical_inputs_and_preserve_newer_admissions() {
        let (first, second) = (receipt("view", 3), receipt("view", 7));
        let same = || "same\nfull text".to_owned();
        let mut queued = BTreeMap::from([(3, (first, same())), (7, (second.clone(), same()))]);
        assert_eq!(
            pending(&mut queued, &[], 2).len(),
            2,
            "old poll cannot erase either admission"
        );
        let consumed = "only observed consumed receipt is removed";
        assert_eq!(pending(&mut queued, &[], 3), [same()], "{consumed}");
        assert_eq!(
            pending(&mut queued, &[second], 9),
            [same()],
            "follow-up keeps admission identity"
        );
        let another = "another view's id is not this input";
        assert!(
            pending(&mut queued, &[receipt("another", 7)], 9).is_empty(),
            "{another}"
        );
        // A resync clears consumed receipts without replayed input events.
        let mut queued = BTreeMap::from([(1, (receipt("view", 1), "consumed".into()))]);
        assert!(pending(&mut queued, &[], 1).is_empty() && queued.is_empty());
    }
}
