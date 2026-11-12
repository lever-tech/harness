//! Serial admission and a resident session thread, which alone holds the engine and journal,
//! between turns too, and for idle metadata and warming appends. Transport threads keep bounded
//! commands and published projections only.
mod admission;
mod children;
mod read;
#[cfg(test)]
mod recovery_tests;
mod resident;
mod settings;
mod work;
use super::{
    Failure, Finished, Receipt, Returned,
    reaper::Reaper,
    registry::{Charge, Link, Parent, QuestionBudget, Registry},
};
use crate::settings::SettingsChange;
use crate::{
    children::ChildStart,
    execution::{self as turn, Channels, Event, NativeHost, RunStart, Task},
};
use lh_core::error::{Error, Result};
use lh_core::lock;
use lh_core::{authority::Question, conversation::PROMPT_LIMIT, json};
use lh_core::{policy::Approval, record::Outcome, record::Record, record::Settings, wire::Effort};
use lh_host::client::{Admission, Admit, AdmitReply, Launch, Status, Stop};
use lh_host::{
    clock::{Clock, Wake},
    config::Config,
    executor::Variables,
    mcp::Servers,
    session,
};
use resident::{Operation, Resident};
use std::{
    collections::{BTreeMap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, TryLockError, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

// This is the session journal. Accepted input is hidden durable input, not a transcript row.
use lh_host::session::LOG;
const REPLAY_COUNT: usize = 256;
const QUESTIONS: usize = 65;
const QUESTION_BYTES: usize = 1024 * 1024;
const RETURNED: usize = 128;
const RETURNED_BYTES: usize = 2 * PROMPT_LIMIT;
// A run id is never reused when an idle, unattached session is evicted. The
// authority incarnation changes on restart, and within it ids are process-unique.
static NEXT_RUN: AtomicU64 = AtomicU64::new(0);
static NEXT_DELIVERY: AtomicU64 = AtomicU64::new(0);
// Warning cursors survive owner eviction and switches within this authority.
static NEXT_WARNING: AtomicU64 = AtomicU64::new(0);
fn next_run() -> Result<u64> {
    next(&NEXT_RUN, "RuntimeRunLimit")
}
/// The next process-unique id of `counter`, or `limit` once they run out.
fn next(counter: &AtomicU64, limit: &'static str) -> Result<u64> {
    (counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1)))
        .map(|n| n + 1)
        .map_err(|_| Error::new(limit))
}

/// A session's version. It is bumped on any change a view shows (a record, live output, a question,
/// settings, warming, busy or returned input), waited on by watches, and passed up to a parent's
/// views and to the authority's loop.
#[derive(Default)]
struct Versions {
    view: u64,
    engine: u64,
}
pub(super) struct Signal {
    version: Mutex<Versions>,
    changed: Condvar,
    /// Socket watches sleep on a private pipe beside incoming commands.
    watchers: Mutex<Vec<Weak<Wake>>>,
    /// A linked child's changes show in its parent's views.
    parent: Mutex<Option<Weak<Signal>>>,
    wake: Option<Arc<Wake>>,
}
impl Signal {
    pub(crate) fn new(wake: Option<Arc<Wake>>) -> Arc<Self> {
        Arc::new(Self {
            version: Mutex::new(Versions { view: 1, engine: 1 }),
            changed: Condvar::new(),
            watchers: Mutex::new(Vec::new()),
            parent: Mutex::new(None),
            wake,
        })
    }
    pub(crate) fn bump(&self) {
        {
            let mut version = lock(&self.version);
            version.view += 1;
            version.engine += 1;
        }
        self.changed.notify_all();
        self.wake_watchers();
        let parent = lock(&self.parent).as_ref().and_then(Weak::upgrade);
        if let Some(parent) = parent {
            parent.bump();
        }
        if let Some(wake) = &self.wake {
            wake.poke();
        }
    }
    pub(crate) fn watch(&self) -> Result<Arc<Wake>> {
        let wake = Wake::new()?;
        self.subscribe(&wake)?;
        Ok(wake)
    }
    pub(crate) fn subscribe(&self, wake: &Arc<Wake>) -> Result<()> {
        let mut watchers = lock(&self.watchers);
        watchers.retain(|watcher| watcher.strong_count() != 0);
        if watchers
            .iter()
            .any(|watcher| watcher.as_ptr() == Arc::as_ptr(wake))
        {
            return Ok(());
        }
        if watchers.len() >= 64 {
            return Err(Error::new("RuntimeClientLimit"));
        }
        watchers.push(Arc::downgrade(wake));
        Ok(())
    }
    fn wake_watchers(&self) {
        lock(&self.watchers).retain(|watcher| {
            if let Some(wake) = watcher.upgrade() {
                wake.poke();
                true
            } else {
                false
            }
        });
    }
    pub(crate) fn version(&self) -> u64 {
        lock(&self.version).view
    }
    fn engine_version(&self) -> u64 {
        lock(&self.version).engine
    }
    /// Every waiter looks at its `stop` again, because nothing changed.
    fn wait_change(&self, since: u64) {
        let mut version = lock(&self.version);
        while version.engine == since {
            version = self
                .changed
                .wait(version)
                .unwrap_or_else(|error| error.into_inner());
        }
    }
    pub(crate) fn nudge(&self) {
        // A read or a waiter detaching wakes engine work without inventing a session
        // change: otherwise a view's Facts query would wake its own watch forever, burning
        // idle CPU and requerying every child.
        lock(&self.version).engine += 1;
        self.changed.notify_all();
        self.wake_watchers();
        if let Some(wake) = &self.wake {
            wake.poke();
        }
    }
    fn wait_engine(&self, since: u64, wait: Duration) -> bool {
        let version = lock(&self.version);
        !self
            .changed
            .wait_timeout_while(version, wait, |v| v.engine == since)
            .unwrap_or_else(|error| error.into_inner())
            .1
            .timed_out()
    }
    pub(crate) fn follow(&self, parent: Option<&Arc<Signal>>) {
        *lock(&self.parent) = parent.map(Arc::downgrade);
    }
    pub(crate) fn wait(&self, since: u64, wait: Duration, stop: &dyn Fn() -> bool) -> u64 {
        let clock = Clock::default();
        let end = clock.now() + wait;
        let mut version = lock(&self.version);
        while version.view <= since && !stop() {
            let left = end.saturating_duration_since(clock.now());
            if left.is_zero() {
                break;
            }
            version = self
                .changed
                .wait_timeout(version, left)
                .unwrap_or_else(|error| error.into_inner())
                .0;
        }
        version.view
    }
}

#[cfg(test)]
struct PostUnwind {
    full: bool,
    reached: std::sync::mpsc::SyncSender<()>,
    unwind: std::sync::mpsc::Receiver<()>,
}
pub(super) struct Session {
    pub(crate) path: PathBuf,
    sessions: Option<PathBuf>,
    registry: Weak<Registry>,
    reaper: Arc<Reaper>,
    approvals: bool,
    /// This process's authority. Run ids restart with it.
    incarnation: String,
    /// The latest run's lines, which its views read with the log.
    live: crate::live::Live,
    progress: Arc<crate::progress::Progress>,
    machine: Mutex<Machine>,
    state: Arc<Mutex<State>>,
    warming: Arc<crate::warming::Lane>,
    pub(crate) signal: Arc<Signal>,
    /// The status every view shares, built once per version.
    cache: Mutex<Option<(u64, Status)>>,
    #[cfg(test)]
    builds: std::sync::atomic::AtomicUsize,
    own: Weak<Session>,
    resident: Mutex<Option<Resident>>,
    writer: Arc<crate::execution::Ownership>,
    read_cache: Mutex<read::Cache>,
    #[cfg(test)]
    post_unwind: Mutex<Option<PostUnwind>>,
    #[cfg(test)]
    effect_unwind: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_finish_publish: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_finish: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Refuses this session's next run id, as an exhausted counter would.
    #[cfg(test)]
    run_limit: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    child_key_error: Mutex<Option<Error>>,
}
struct Machine {
    cfg: Option<Config>,
    servers: Option<Arc<Servers>>,
    variables: Option<Arc<Variables>>,
    pending: SettingsChange,
    /// Counts merges into `pending`, so a write of an older snapshot never clears a
    /// newer change.
    revision: u64,
    clock: Clock,
    pin: Option<Pin>,
}
struct Pin {
    interval: u64,
    link: Link,
    on_end: Arc<dyn Fn() + Send + Sync>,
}
/// Child progress is part of the real owner's state, never a second promise, cancellation flag or
/// condition variable. The owner's Signal wakes every admission and completion waiter, and a token
/// prevents retargeting a later child.
struct ChildProgress {
    interval: u64,
    stopping: bool,
    result: Option<Result<Outcome>>,
    admitted: Option<Receipt>,
    delivered: Option<u64>,
}
impl ChildProgress {
    fn new(interval: u64) -> Self {
        Self {
            interval,
            stopping: false,
            result: None,
            admitted: None,
            delivered: None,
        }
    }
}
struct View {
    name: Option<String>,
    returned_through: u64,
    returned_acknowledged: u64,
    receiver: Receiver,
    offer: Option<Offer>,
    /// The last run this view admitted itself, and how it ended.
    run: Option<u64>,
    ended: Option<Failure>,
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Receiver {
    #[default]
    Passive,
    Terminal,
    Own,
}
struct Offer {
    generation: u64,
    epoch: u64,
    inputs: Vec<Receipt>,
}
/// A waiting or returned input. Returned ones share the ledger's immutable bytes; only a
/// status response materializes owned transport text, and eviction loses no delivery fact.
struct Prompt {
    recipient: Option<String>,
    receipt: Receipt,
    /// Shared immutable ledger bytes, never an alternative delivery source.
    text: Arc<str>,
    parent: bool,
    fenced: bool,
}
impl Prompt {
    fn returned(&self, generation: u64) -> Returned {
        Returned {
            receipt: self.receipt.clone(),
            text: self.text.to_string(),
            fenced: self.fenced,
            sequence: generation,
        }
    }
    fn id(&self) -> lh_engine::input::Id {
        lh_engine::input::Id {
            client: self.receipt.client.clone(),
            id: self.receipt.id,
        }
    }
    #[cfg(test)]
    fn accepted(&self) -> lh_engine::input::Accepted {
        lh_engine::input::Accepted {
            id: self.id(),
            text: self.text.to_string(),
        }
    }
}
/// Bounded uncommitted envelopes and reply routes. Accepted bodies belong to History, and
/// this table is released after the serialized journal transaction.
#[derive(Default)]
struct Admissions {
    next: u64,
    bytes: usize,
    queued: VecDeque<(u64, lh_engine::admission::Command)>,
    routes: BTreeMap<u64, AdmissionRoute>,
}
struct AdmissionRoute {
    view: String,
    key: lh_core::input::Key,
    bytes: usize,
    expected: Option<u64>,
    initial: bool,
    scripted: bool,
    run: u64,
    reply: std::sync::mpsc::SyncSender<Result<AdmitReply>>,
}
impl Admissions {
    fn push(&mut self, text: String, at_ms: u64, route: AdmissionRoute) -> Result<u64> {
        if self.routes.len() == lh_core::input::PENDING_LIMIT
            || self.bytes + text.len() > lh_core::input::PENDING_BYTES
        {
            return Err(Error::new("QueueFull"));
        }
        self.next = self
            .next
            .checked_add(1)
            .ok_or(Error::new("AdmissionRouteLimit"))?;
        self.bytes += text.len();
        let command = lh_engine::admission::Command {
            route: self.next,
            key: route.key.clone(),
            text,
            origin: lh_core::record::InputOrigin::View,
            at_ms,
        };
        self.queued.push_back((self.next, command));
        self.routes.insert(self.next, route);
        Ok(self.next)
    }
    fn busy_queued(&self) -> Option<usize> {
        (self.queued.iter()).position(|(id, _)| self.routes.get(id).is_some_and(|r| !r.initial))
    }
    fn remove(&mut self, id: u64) -> Option<AdmissionRoute> {
        let route = self.routes.remove(&id)?;
        self.queued.retain(|(known, _)| *known != id);
        self.bytes -= route.bytes;
        Some(route)
    }
}
#[derive(Default)]
struct Acknowledgements {
    next: u64,
    queued: VecDeque<lh_engine::admission::Acknowledgement>,
    routes: BTreeMap<u64, AckRoute>,
}
struct AckRoute {
    epoch: u64,
    receipts: Vec<Receipt>,
    view: String,
    through: u64,
    inputs: Vec<u64>,
    replies: Vec<std::sync::mpsc::SyncSender<Result<()>>>,
}
struct Pending {
    question: Question,
    bytes: usize,
    _charge: Option<Charge>,
    reply: Option<std::sync::mpsc::SyncSender<Result<Approval>>>,
}
// A fresh target for each turn, even when the same worker continues it.
struct Run {
    id: u64,
    seen: Option<u64>,
    handle: RunControl,
}
#[derive(Default)]
struct State {
    busy: Option<u64>,
    finishing: bool,
    #[cfg(test)]
    panic_on_ask: bool,
    send_now: Option<u64>,
    // Protect a fast-tracked run until its initial prompt is recorded.
    restarted: Option<u64>,
    log_end: Option<u64>,
    /// Run association and read-side projection only. Bodies are copied from the ledger after
    /// sync and are never a source for engine delivery.
    launch: Option<lh_core::input::Key>,
    pending: VecDeque<Prompt>,
    inserting: Option<lh_engine::input::Id>,
    admissions: Admissions,
    acknowledgements: Acknowledgements,
    reads: VecDeque<read::Request>,
    recovery_epoch: u64,
    questions: BTreeMap<u64, Pending>,
    question_bytes: usize,
    /// The warnings published so far, with their sequence. Memory only: a warning may echo the
    /// provider or the request, which no file holds.
    warnings: VecDeque<(u64, String)>,
    last: Option<Failure>,
    views: BTreeMap<String, View>,
    returned: VecDeque<Prompt>,
    returned_bytes: usize,
    settings_pending: bool,
    /// A run faulted the session's log, and the next run reopens it.
    log_failed: bool,
    /// Why the last idle refresh billing was dropped, said once.
    shutting_down: bool,
    handle: Option<RunControl>,
    link: Option<Link>,
    child: Option<ChildProgress>,
    pinned: bool,
    budget: Option<Arc<QuestionBudget>>,
}
fn try_lock<T>(mutex: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match mutex.try_lock() {
        Ok(guard) => Some(guard),
        Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}
impl Session {
    #[cfg(test)]
    pub(crate) fn new(path: PathBuf, sessions: PathBuf, clock: Clock) -> Arc<Self> {
        Self::registered(
            path,
            Some(sessions),
            clock,
            Weak::new(),
            true,
            Reaper::new(Clock::default(), None).unwrap(),
            lh_host::file::random().unwrap(),
            None,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn registered(
        path: PathBuf,
        sessions: Option<PathBuf>,
        clock: Clock,
        registry: Weak<Registry>,
        approvals: bool,
        reaper: Arc<Reaper>,
        incarnation: String,
        wake: Option<Arc<Wake>>,
    ) -> Arc<Self> {
        // A filesystem length is not an applied/validated publication boundary.
        let log_end = None;
        let budget = registry.upgrade().map(|registry| registry.budget.clone());
        let signal = Signal::new(wake);
        let lines = signal.clone();
        let live = crate::live::Live::new(Some(Arc::new(move || lines.bump())));
        let changed = signal.clone();
        let warming = crate::warming::Lane::new(clock.clone(), Arc::new(move || changed.bump()));
        Arc::new_cyclic(|own| Self {
            own: own.clone(),
            signal,
            cache: Mutex::new(None),
            #[cfg(test)]
            builds: std::sync::atomic::AtomicUsize::new(0),
            path,
            sessions,
            registry,
            reaper,
            approvals,
            incarnation,
            progress: Arc::new(crate::progress::Progress::new(
                clock.clone(),
                Some(live.clone()),
            )),
            live,
            resident: Mutex::new(None),
            writer: Arc::default(),
            read_cache: Mutex::new(read::Cache::default()),
            #[cfg(test)]
            post_unwind: Mutex::new(None),
            #[cfg(test)]
            effect_unwind: Mutex::new(None),
            warming,
            machine: Mutex::new(Machine {
                cfg: None,
                servers: Some(Arc::new(Servers::new(clock.clone()))),
                variables: None,
                clock,
                pending: SettingsChange::default(),
                revision: 0,
                pin: None,
            }),
            #[cfg(test)]
            after_finish_publish: Mutex::new(None),
            #[cfg(test)]
            before_finish: Mutex::new(None),
            #[cfg(test)]
            run_limit: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            child_key_error: Mutex::new(None),
            state: Arc::new(Mutex::new(State {
                log_end,
                budget,
                ..State::default()
            })),
        })
    }
    pub(crate) fn attached(&self) -> bool {
        !lock(&self.state).views.is_empty()
    }
    pub(crate) fn accepting(&self, run: u64) -> bool {
        let state = lock(&self.state);
        state.busy == Some(run) && !state.shutting_down && !state.cancelling()
    }
    /// Whether `run` still parents its linked children: a first cancel stops only the run's own
    /// work, so its children go on acting.
    pub(crate) fn parenting(&self, run: u64) -> bool {
        let state = lock(&self.state);
        state.busy == Some(run) && !state.shutting_down && !state.unlinked()
    }
    pub(crate) fn link(&self) -> Option<(Link, u64)> {
        let state = lock(&self.state);
        let run = state.busy?;
        let link = state.link.as_ref()?;
        if link.flag.load(Ordering::Acquire) {
            return None;
        }
        Some((link.clone(), run))
    }
    pub(crate) fn attach(&self, client: &str, name: Option<String>) -> Result<()> {
        if name
            .as_deref()
            .is_some_and(|name| !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidSettings"));
        }
        let mut state = lock(&self.state);
        if state.shutting_down {
            return Err(Error::new("RuntimeStopping"));
        }
        if state.views.len() >= 64 || state.views.contains_key(client) {
            return Err(Error::new("RuntimeViewLimit"));
        }
        state.views.insert(
            client.into(),
            View {
                name,
                returned_through: 0,
                returned_acknowledged: 0,
                receiver: Receiver::Passive,
                offer: None,
                run: None,
                ended: None,
            },
        );
        Ok(())
    }
    /// A receiving capability is explicit, never inferred from a status poll.
    pub(crate) fn receive(&self, client: &str) -> Result<()> {
        let mut state = lock(&self.state);
        let view = state
            .views
            .get_mut(client)
            .ok_or(Error::new("RuntimeView"))?;
        if view.receiver == Receiver::Own {
            return Err(Error::new("RecoveryCapability"));
        }
        view.receiver = Receiver::Terminal;
        Ok(())
    }
    pub(crate) fn detach(&self, client: &str) {
        let _machine = lock(&self.machine);
        let mut state = lock(&self.state);
        state.views.remove(client);
        let committing: Vec<_> = state
            .acknowledgements
            .routes
            .values()
            .flat_map(|route| route.inputs.iter().copied())
            .collect();
        for recovery in &mut state.returned {
            if recovery.recipient.as_deref() == Some(client)
                && !committing.contains(&recovery.receipt.input)
            {
                recovery.recipient = None;
            }
        }
        let stop = state.views.is_empty() && state.busy.is_none();
        drop(state);
        if stop {
            self.warming.stop();
        }
        // An input this view held is now another view's to claim.
        self.signal.bump();
    }
    pub(crate) fn owns_writer(&self) -> bool {
        self.writer.holds(&self.path)
    }
    pub(crate) fn busy(&self) -> Option<u64> {
        lock(&self.state).busy
    }
    pub(crate) fn next_tick(&self) -> Option<Duration> {
        self.warming.next_tick()
    }
    pub(crate) fn interrupt(&self) {
        let handle = {
            let mut state = lock(&self.state);
            state.shutting_down = true;
            state.handle.clone()
        };
        self.warming.stop();
        // stop synchronously publishes Resolved, so no callback lock is held.
        if let Some(handle) = handle {
            handle.stop();
        }
        self.signal.bump();
    }
    /// Runs on a shutdown worker, outside the authority deadline loop. Even idle views may
    /// still hold this Session, so release MCP resources here, not with the last transport
    /// thread's eventual drop.
    pub(crate) fn shutdown(&self) {
        self.interrupt();
        loop {
            let version = self.signal.version();
            self.maintain();
            if self.retire() {
                return;
            }
            // The run ending changes the version; reaper capacity does not,
            // so look again after a while too.
            self.signal
                .wait(version, Duration::from_millis(100), &|| false);
        }
    }
    /// Reserves before releasing this owner's last set reference; normal eviction also checks
    /// idle and unattached under the registry map lock. Full cleanup capacity leaves MCP
    /// resources with this owner, warming stops before retirement, and pending billing must be
    /// saved first.
    pub(crate) fn retire(&self) -> bool {
        let Some(mut machine) = try_lock(&self.machine) else {
            return false;
        };
        // The worker publishes idle only after it returns its writer borrow and all approval
        // callbacks, and it never joins a parent waiting on a child.
        if lock(&self.state).busy.is_some() || self.resident_pending() {
            return false;
        }
        self.warming.stop();
        if self.warming.retained() {
            return false;
        }
        if let Some(servers) = &machine.servers {
            if self.reaper.try_retire(servers).is_err() {
                return false;
            }
            machine.servers = None;
        }
        if self.writer.present() && self.own.strong_count() != 0 {
            // A journal is never closed, and its thread never joined, under the registry map lock;
            // the owner stays mapped until the resident confirms closure.
            let _ = self.dispatch(Operation::RetireJournal);
            return false;
        }
        true
    }
    pub(crate) fn retained(&self) -> bool {
        let state = lock(&self.state);
        let retained = state.busy.is_some() || state.settings_pending || state.pinned;
        drop(state);
        retained || self.warming.retained() || self.resident_pending()
    }
    /// Maintenance never owns inference or completion: it propagates linked cancellation, ticks
    /// warming, persists idle metadata and settings, and releases finished pins. Warming timers
    /// alone retain no owner.
    pub(crate) fn maintain(&self) {
        self.maintain_settings(true);
    }
    pub(crate) fn maintain_settings(&self, settings: bool) {
        let Some(mut machine) = try_lock(&self.machine) else {
            return;
        };
        let (cancelled, finished) = {
            let state = lock(&self.state);
            (
                state.parent_cancelled(machine.pin.as_ref()),
                state
                    .child
                    .as_ref()
                    .is_some_and(|child| child.result.is_some()),
            )
        };
        let handle = cancelled
            .then(|| lock(&self.state).handle.clone())
            .flatten();
        if let Some(handle) = handle {
            handle.stop();
        }
        if finished
            && machine.pin.as_ref().is_some_and(|pin| {
                pin.link.flag.load(Ordering::Acquire) || lock(&self.state).shutting_down
            })
        {
            machine.pin = None;
            lock(&self.state).pinned = false;
        }
        // No authority lock is held across the disk access below.
        drop(machine);
        let (active, attached, stopping, cancelled) = {
            let state = lock(&self.state);
            (
                state.busy.is_some(),
                !state.views.is_empty(),
                state.shutting_down,
                state.cancelling(),
            )
        };
        // Another process may have written the log since this owner did, so the log is looked at
        // only when an idle refresh is due, never on every status.
        let log_end = (!active && self.warming.due())
            .then(|| std::fs::metadata(self.path.join(LOG)).map_or(0, |m| m.len()));
        let before = self.warming.status();
        self.warming
            .tick(active, attached, stopping, cancelled, log_end);
        if self.warming.status() != before {
            self.signal.bump();
        }
        if settings {
            self.schedule_maintenance();
        }
    }
    // Idle refresh billing goes through the owner's one writer. The worker appends what
    // finishes while it holds the writer; billing the log cannot take is dropped with one
    // warning, never held.
    fn idle_warming(&self, host: &mut NativeHost) {
        if lock(&self.state).busy.is_some() {
            return;
        }
        let mut appended = Vec::new();
        let records = self.warming.take_records();
        for error in self.warming.unsaid() {
            self.diagnose_on(host, error);
        }
        if records.is_empty() {
            return;
        }
        let result: Result<()> = (|| {
            let mut writer = host.writer(&self.path, &lh_host::cancel::Flag::new(false))?;

            for warm in records {
                let record = Record::Warm(warm);
                writer.append(record.clone())?;

                self.warming.boundary(writer.bytes());
                appended.push((record, writer.bytes()));
            }
            Ok(())
        })();
        let failed = host.release();
        let mut state = lock(&self.state);
        state.log_failed |= failed;
        for (record, end) in appended {
            let _ = state.event(Event::Record(record), end);
        }
        drop(state);
        if let Err(error) = result {
            self.diagnose_on(host, error.during("saving cache warming"));
        }
        self.signal.bump();
    }
    pub(crate) fn acknowledge(&self, client: &str, returned: u64) -> Result<()> {
        if returned != 0 {
            // The current journal is revalidated BEFORE even a completed generation retry is
            // accepted, so a replacement never inherits its capability.
            self.load_recovery()?;
        }
        if lock(&self.state)
            .acknowledgement(client, returned)?
            .is_empty()
        {
            return Ok(());
        }
        let machine = lock(&self.machine);
        let mut state = lock(&self.state);
        let receipts = state.acknowledgement(client, returned)?;
        if receipts.is_empty() {
            return Ok(());
        }
        let inputs: Vec<_> = receipts.iter().map(|receipt| receipt.input).collect();
        let epoch = state.recovery_epoch;
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let pending = state
            .acknowledgements
            .routes
            .values_mut()
            .find(|r| r.view == client && r.through == returned);
        if let Some(pending) = pending {
            if pending.replies.len() >= 64 {
                return Err(Error::new("RuntimeCommandLimit"));
            }
            pending.replies.push(send);
        } else {
            let acks = &mut state.acknowledgements;
            if acks.routes.len() >= 64 {
                return Err(Error::new("RuntimeCommandLimit"));
            }
            acks.next = acks
                .next
                .checked_add(1)
                .ok_or(Error::new("RuntimeCursor"))?;
            let route = acks.next;
            acks.queued
                .push_back(lh_engine::admission::Acknowledgement {
                    route,
                    inputs: inputs.clone(),
                });
            acks.routes.insert(
                route,
                AckRoute {
                    epoch,
                    receipts,
                    view: client.into(),
                    through: returned,
                    inputs,
                    replies: vec![send],
                },
            );
        }
        drop(state);
        self.dispatch(Operation::Service)?;
        drop(machine);
        self.signal.bump();
        receive
            .recv()
            .map_err(|_| Error::new("RuntimeEngineFailed"))?
    }
    fn acknowledgements(&self) -> Vec<lh_engine::admission::Acknowledgement> {
        let mut state = lock(&self.state);
        let count = state.acknowledgements.queued.len().min(16);
        state.acknowledgements.queued.drain(..count).collect()
    }
    fn validate_ack(&self, route: u64, history: &lh_core::history::History) -> Result<()> {
        let state = lock(&self.state);
        let route = state
            .acknowledgements
            .routes
            .get(&route)
            .ok_or(Error::new("RecoveryObsolete"))?;
        if route.epoch != history.epoch
            || route.receipts.iter().any(|receipt| {
                history.inputs.get(receipt.input).is_some_and(|pending| {
                    pending.client != receipt.client || pending.id != receipt.id
                })
            })
        {
            return Err(Error::new("RecoveryObsolete"));
        }
        Ok(())
    }
    fn acknowledged(&self, route: u64, result: Result<()>, end: u64) {
        let mut state = lock(&self.state);
        let Some(route) = state.acknowledgements.routes.remove(&route) else {
            return;
        };
        if result.is_ok() {
            state
                .returned
                .retain(|r| !route.inputs.contains(&r.receipt.input));
            state.returned_bytes = state.returned.iter().map(|r| r.text.len()).sum();
            if let Some(view) = state.views.get_mut(&route.view) {
                view.returned_acknowledged = route.through;
                if view
                    .offer
                    .as_ref()
                    .is_some_and(|offer| offer.generation == route.through)
                {
                    view.offer = None;
                }
            }
            state.log_end = Some(end);
        } else {
            state.log_failed |= result
                .as_ref()
                .is_err_and(|error| error.name() != "RecoveryObsolete");
            if !state.views.contains_key(&route.view) {
                for recovery in &mut state.returned {
                    if recovery.recipient.as_deref() == Some(&route.view) {
                        recovery.recipient = None;
                    }
                }
            }
        }
        drop(state);
        for reply in route.replies {
            let _ = reply.try_send(result.clone());
        }
        self.signal.bump();
    }
    fn service_on(&self, host: &mut NativeHost) {
        // At idle this is the same serialized engine and journal as a run; during an effect the
        // ordinary engine stack drains these commands instead.
        for command in self.acknowledgements() {
            let result = (|| {
                let mut writer = host.writer(&self.path, &lh_host::cancel::Flag::new(false))?;
                self.project_recovery(
                    writer.history.inputs.pending().cloned().collect(),
                    writer.bytes(),
                    writer.history.epoch,
                );
                self.validate_ack(command.route, writer.history)?;
                if command
                    .inputs
                    .iter()
                    .all(|id| writer.history.inputs.get(*id).is_none())
                {
                    writer
                        .journal
                        .fence(lh_host::session::journal::Fence::Acked)
                } else {
                    writer.append(Record::Acked {
                        inputs: command.inputs.clone(),
                    })
                }
            })();
            let end = host.journal.as_ref().map_or(0, |j| j.durable_end());
            host.release();
            self.acknowledged(command.route, result, end);
        }
        self.service_delegated(host);
        if self.has_ordinary_reads() {
            if let Err(error) = self.reconcile_children(host) {
                // A descendant's failure cannot refuse our local evidence.
                self.refuse_ordinary_reads(error);
                return;
            }
            match host.writer(&self.path, &lh_host::cancel::Flag::new(false)) {
                Ok(writer) => self.service_reads(
                    writer.history,
                    writer.journal.projection_end(),
                    writer.journal.durable_end(),
                ),
                Err(error) if error.name() == Error::FILE_NOT_FOUND => {
                    match host.reserved_history() {
                        Some(history) => self.service_reads(history, Ok(0), 0),
                        None => self.refuse_reads(error),
                    }
                }
                Err(error) => self.refuse_reads(error),
            }
            host.release();
        }
    }
    fn recover_on(&self, host: &mut NativeHost) -> Result<()> {
        self.reconcile_children(host)?;
        let projected = match host.writer(&self.path, &lh_host::cancel::Flag::new(false)) {
            Ok(writer) => (
                writer.history.inputs.pending().cloned().collect::<Vec<_>>(),
                writer.history.epoch,
            ),
            Err(e) if e.name() == Error::FILE_NOT_FOUND => (Vec::new(), 0),
            Err(_) => {
                // An unreadable journal holds no recoverable input, and its refusal reaches views
                // through the run that met it.
                host.release();
                return Ok(());
            }
        };
        let end = host.journal.as_ref().map(|j| j.applied_end());
        host.release();
        self.project_recovery(projected.0, end.unwrap_or(0), projected.1);
        Ok(())
    }
    fn project_recovery(&self, projected: Vec<lh_core::input::Pending>, end: u64, epoch: u64) {
        let mut state = lock(&self.state);
        let changed = state.recovery_epoch != epoch || state.log_end != Some(end);
        if state.recovery_epoch != epoch {
            state.returned.clear();
            state.returned_bytes = 0;
            for view in state.views.values_mut() {
                view.offer = None;
                view.returned_acknowledged = 0;
            }
            if state.recovery_epoch != 0 {
                state.pending.retain(|prompt| {
                    projected.iter().any(|pending| {
                        pending.input == prompt.receipt.input
                            && pending.client == prompt.receipt.client
                            && pending.id == prompt.receipt.id
                    })
                });
            }
            state.recovery_epoch = epoch;
        }
        let before = state.returned.len();
        let prompts = projected
            .into_iter()
            .filter(|p| {
                !state.returned.iter().any(|r| {
                    r.receipt.input == p.input
                        && r.receipt.client == p.client
                        && r.receipt.id == p.id
                }) && !state.pending.iter().any(|r| {
                    r.receipt.input == p.input
                        && r.receipt.client == p.client
                        && r.receipt.id == p.id
                })
            })
            .map(|p| Prompt {
                recipient: None,
                receipt: Receipt {
                    input: p.input,
                    client: p.client,
                    id: p.id,
                },
                text: p.text,
                parent: matches!(p.origin, lh_core::record::InputOrigin::Parent { .. }),
                fenced: p.fenced,
            })
            .collect();
        state.project_returned(prompts);
        state.log_end = Some(end);
        let changed = changed || before != state.returned.len();
        drop(state);
        if changed {
            self.signal.bump();
        }
    }
    fn load_recovery(&self) -> Result<()> {
        {
            let state = lock(&self.state);
            if state.busy.is_some() {
                return Ok(());
            }
        }
        // A contended machine is an admission in progress, so a later poll recovers, and a
        // published poll never waits on it.
        let Some(machine) = try_lock(&self.machine) else {
            return Ok(());
        };
        let state = lock(&self.state);
        if state.busy.is_some() {
            return Ok(());
        }
        drop(state);
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        self.dispatch(Operation::Recover(send))?;
        drop(machine);
        receive
            .recv()
            .map_err(|_| Error::new("RuntimeEngineFailed"))?
    }
    #[cfg(test)]
    pub(crate) fn admit(
        self: &Arc<Self>,
        client: &str,
        id: u64,
        admit: Admit,
        launch: &Launch,
    ) -> Result<Admission> {
        let bytes = lh_host::file::sha256(client.as_bytes());
        self.admit_key(
            client,
            lh_core::input::Key {
                client: lh_core::digest::hex(&bytes[..8]),
                id,
            },
            admit,
            launch,
        )
    }
    #[cfg(test)]
    pub(crate) fn admit_key(
        self: &Arc<Self>,
        view: &str,
        key: lh_core::input::Key,
        admit: Admit,
        launch: &Launch,
    ) -> Result<Admission> {
        self.admit_key_report(view, key, admit, launch)?
            .into_result()
    }
    fn diagnose_on(&self, host: &mut NativeHost, error: Error) -> Error {
        if error.diagnosed() {
            return error;
        }
        let clock = lock(&self.machine).clock.clone();
        let root = self
            .sessions
            .as_deref()
            .and_then(std::path::Path::parent)
            .or_else(|| self.path.parent())
            .unwrap_or(&self.path);
        // Diagnostics may use an already-owned healthy journal, never reopen a
        // failed transaction or acquire authority over a refused admission.
        let owned = host.journal.as_ref().is_some_and(|journal| !journal.failed);
        let mut writer = if owned {
            host.writer(&self.path, &lh_host::cancel::Flag::new(false))
        } else {
            Err(Error::new("DiagnosticNoWriter"))
        };
        let mut emit = |event, end: Option<u64>| {
            let result = if let Some(end) = end {
                lock(&self.state).event(event, end)
            } else {
                Ok(())
            };
            self.signal.bump();
            result
        };
        crate::diagnostics::report(
            writer.as_mut().map_err(|error| error.clone()),
            root,
            Some(&self.live),
            error,
            &clock,
            &mut emit,
        )
    }

    fn target(&self, id: u64, seen: Option<u64>) -> Run {
        self.progress.begin(id);
        Run {
            id,
            seen,
            handle: RunControl::new(id, &self.state, &self.signal, &self.progress),
        }
    }
    /// Publishes this run and recovers input in one transaction. A follow-up keeps the worker's
    /// full configuration, environment and MCP set.
    fn next_run(&self) -> Result<u64> {
        #[cfg(test)]
        if self.run_limit.load(Ordering::Relaxed) {
            return Err(Error::new("RuntimeRunLimit"));
        }
        next_run()
    }
    /// Publishes an engine-selected transition. Native admission may revoke a racing stop or fail
    /// to allocate a run, but it never invents a follow-up.
    fn publish(
        &self,
        run: &mut Run,
        mut end: Finished,
        offered: Option<&lh_engine::input::Accepted>,
        forced: bool,
        idle: bool,
    ) -> Option<String> {
        let machine = lock(&self.machine);
        let mut state = lock(&self.state);
        if state.busy != Some(run.id) {
            // A completion from a run this owner no longer holds. Publish its
            // failure; a different live run keeps its own state and prompts.
            let no_run = state.busy.is_none();
            if no_run {
                state.finishing = false;
                state.handle = None;
                state.link = None;
                state.send_now = None;
                state.inserting = None;
                state.launch = None;
                state.restarted = None;
                state.questions.clear();
                state.question_bytes = 0;
                if end.recorded {
                    end.done = None;
                    state.log_end = end.log_end;
                }
            }
            end.outcome = None;
            end.error = Some("RuntimeEngineFailed".into());
            end.done = None;
            let failure = Failure {
                run: end.run,
                recorded: end.recorded,
                done: end.done,
                outcome: end.outcome,
                error: end.error,
                diagnostic: end.diagnostic,
            };
            for view in state.views.values_mut() {
                if view.run == Some(failure.run) {
                    view.ended = Some(failure.clone());
                }
            }
            if no_run {
                state.last = Some(failure);
            }
            let mut notify = None;
            if no_run
                && let Some(pin) = &machine.pin
                && state
                    .child
                    .as_ref()
                    .is_some_and(|child| child.interval == pin.interval && child.result.is_none())
            {
                state.finish_child(pin.interval, Err(Error::new("RuntimeEngineFailed")));
                notify = Some(pin.on_end.clone());
            }
            drop(state);
            self.signal.bump();
            drop(machine);
            if let Some(notify) = notify {
                notify();
            }
            return None;
        }
        let (next, stopped) = self.accept_continuation(&machine, &mut state, run, offered, forced);
        // The engine still borrows the resident journal, so final idle publication waits for run
        // and effect cleanup, even when a racing stop revoked next.
        if !idle && next.is_none() {
            return None;
        }
        state.send_now = None;
        state.inserting = None;
        if end.recorded {
            end.done = None;
            state.log_end = end.log_end;
        }
        if state.shutting_down {
            end.outcome = None;
            end.error = Some("RuntimeInterrupted".into());
        }
        let mut prompts = std::mem::take(&mut state.pending);
        state.launch = None;
        // An unwind cancels native tasks through their run flag. That teardown signal is not an
        // explicit Stop, so it must not hide the original engine failure from a linked parent.
        let result = if stopped && end.error.as_deref() != Some("RuntimeEngineFailed") {
            Err(Error::new(Error::CANCELLED))
        } else if let Some(error) = &end.error {
            Err(Error::new("ChildFailed").with(lh_core::error::Fact::Reason(error.clone())))
        } else {
            Ok(end.outcome.unwrap_or(Outcome::Completed))
        };
        end.log_end = state.log_end;
        let failure = Failure {
            run: end.run,
            recorded: end.recorded,
            done: end.done,
            outcome: end.outcome,
            error: end.error,
            diagnostic: end.diagnostic,
        };
        for view in state.views.values_mut() {
            if view.run == Some(failure.run) {
                view.ended = Some(failure.clone());
            }
        }
        state.last = Some(failure);
        state.questions.clear();
        state.question_bytes = 0;
        state.finishing = false;
        let mut notify = None;
        let text = if let Some((id, input)) = next {
            let position = prompts
                .iter()
                .position(|p| p.id() == input)
                .expect("offered identity");
            let first = prompts.remove(position).expect("offered input");
            let text = offered.expect("engine-selected input").text.clone();
            state.launch = Some(first.id());
            prompts.push_front(first);
            state.pending = prompts;
            state.restarted = forced.then_some(id);
            *run = self.target(id, state.log_end.or(Some(0)));
            state.busy = Some(id);
            state.handle = Some(run.handle.clone());
            Some(text)
        } else {
            prompts.retain(|p| !p.parent);
            state.project_returned(prompts);
            state.busy = None;
            state.restarted = None;
            state.handle = None;
            state.link = None;
            if let Some(pin) = &machine.pin
                && state
                    .child
                    .as_ref()
                    .is_some_and(|child| child.interval == pin.interval && child.result.is_none())
            {
                state.finish_child(pin.interval, result);
                notify = Some(pin.on_end.clone());
            }
            None
        };
        let stop_warming = state.shutting_down || state.views.is_empty() || stopped;
        drop(state);
        self.signal.bump();
        if text.is_none() {
            self.warming.set_active(false);
            if stop_warming {
                self.warming.stop();
            }
        }
        #[cfg(test)]
        {
            let after = lock(&self.after_finish_publish).take();
            if let Some(after) = after {
                after();
            }
        }
        drop(machine);
        if let Some(notify) = notify {
            notify();
        }
        text
    }
    fn accept_continuation(
        &self,
        machine: &Machine,
        state: &mut State,
        run: &Run,
        offered: Option<&lh_engine::input::Accepted>,
        forced: bool,
    ) -> (Option<(u64, lh_engine::input::Id)>, bool) {
        let parent_cancelled = state.parent_cancelled(machine.pin.as_ref());
        let stopped = run.handle.stopped() || parent_cancelled;
        let authorized = !state.shutting_down
            && !parent_cancelled
            && if forced {
                state.send_now == Some(run.id)
            } else {
                !stopped
            };
        let selected = offered
            .filter(|_| authorized)
            .filter(|input| state.pending.iter().any(|p| p.id() == input.id));
        let next = selected.and_then(|input| {
            self.next_run()
                .map(|id| (id, input.id.clone()))
                .inspect_err(|error| {
                    let _ = state.warn(format!("follow-up not started: {}", error.name()));
                })
                .ok()
        });
        (next, stopped)
    }
    pub(crate) fn answer(&self, run: u64, id: u64, approval: Approval) -> bool {
        let _machine = lock(&self.machine);
        if !self.accepting(run) {
            return false;
        }
        let handle = lock(&self.state).handle.clone();
        handle.is_some_and(|handle| handle.answer(id, approval))
    }
    pub(crate) fn send_now(&self, run: u64) -> bool {
        let machine = lock(&self.machine);
        let mut state = lock(&self.state);
        if state.busy != Some(run)
            || state.shutting_down
            || state.parent_cancelled(machine.pin.as_ref())
            || state.handle.as_ref().is_none_or(RunControl::stopped)
            || state.send_now.is_some()
            || (state.launch.is_some() && state.restarted == Some(run))
            || state.waiting().next().is_none()
            || state.inserting.is_some()
        {
            return false;
        }
        state.send_now = Some(run);
        let handle = state.handle.clone().expect("running handle");
        // A stop removes the questions and answers their channels under the state lock.
        drop(state);
        self.warming.stop();
        handle.stop();
        true
    }
    pub(crate) fn stop(&self, run: u64) -> Stop {
        let _machine = lock(&self.machine);
        let (handle, override_send) = {
            let mut state = lock(&self.state);
            if state.busy != Some(run) {
                return Stop::Ended;
            }
            let override_send = state.send_now.take() == Some(run);
            (state.handle.clone(), override_send)
        };
        let Some(handle) = handle else {
            return Stop::Ended;
        };
        if !override_send && handle.stopped() {
            return Stop::AlreadyStopping;
        }
        // An ordinary stop overrides send-now, even when that intent stopped the same handle
        // already: restart authorization never survives Ctrl-C.
        self.warming.stop();
        handle.stop();
        Stop::Stopped
    }
    /// What no view can read from the session's files, as a whole and with no children: an owner
    /// on its own, for tests.
    #[cfg(test)]
    pub(crate) fn status(
        &self,
        client: &str,
        returned: u64,
        warnings: u64,
        claim: bool,
    ) -> Result<Status> {
        self.view(client, returned, warnings, claim, &|_| Vec::new())
            .map(|(_, status)| status)
    }
    /// `client`'s status, with the version it was built at. The part every view shares is built
    /// once per version, with `children`'s questions for the run holding the session; only this
    /// view's input, own run end and new warnings are its own.
    pub(crate) fn view(
        &self,
        client: &str,
        returned: u64,
        warnings: u64,
        claim: bool,
        children: &dyn Fn(u64) -> Vec<Question>,
    ) -> Result<(u64, Status)> {
        self.acknowledge(client, returned)?;
        if !claim
            && {
                let state = lock(&self.state);
                state.busy.is_none() && state.log_end.is_none()
            }
            && !self.resident_pending()
        {
            // A cold nonclaiming follower needs an owner-validated boundary too, but
            // returned input is never recovered or claimed just to publish a read
            // fence, and a resident at work publishes its own: never wait on it.
            self.read(lh_core::projection::Read::Facts)?;
        }
        if claim {
            self.load_recovery()?;
        }
        let (version, mut status) = self.shared(children);
        // A run's end, its idle state and the input it returned are published together, so read
        // after the shared part: none is older than the busy it shows.
        let mut state = lock(&self.state);
        // A valid cursor can precede this owner's recreation, or come from another
        // session in the same authority.
        if warnings > NEXT_WARNING.load(Ordering::Relaxed) {
            return Err(Error::new("RuntimeCursor"));
        }
        status.returned = state.recover(client, claim)?;
        status.ended = state.views.get(client).and_then(|view| view.ended.clone());
        drop(state);
        status.status = self
            .progress
            .snapshot()
            .filter(|progress| status.busy == Some(progress.run));
        status.warnings.retain(|(sequence, _)| *sequence > warnings);
        Ok((version, status))
    }
    fn shared(&self, children: &dyn Fn(u64) -> Vec<Question>) -> (u64, Status) {
        let mut cache = lock(&self.cache);
        // The version is read before building, because a change during the build makes
        // a newer one.
        let version = self.signal.version();
        if let Some((built, status)) = cache.as_ref()
            && *built == version
        {
            return (version, status.clone());
        }
        #[cfg(test)]
        self.builds.fetch_add(1, Ordering::Relaxed);
        let mut status = {
            let state = lock(&self.state);
            Status {
                incarnation: self.incarnation.clone(),
                warming: self.warming.status(),
                busy: state.busy,
                status: None,
                seen: state.log_end,
                queued: state
                    .pending
                    .iter()
                    .filter(|prompt| prompt.receipt.input != 0)
                    .map(|prompt| prompt.receipt.clone())
                    .collect(),
                questions: state
                    .questions
                    .values()
                    .map(|pending| pending.question.clone())
                    .collect(),
                returned: Vec::new(),
                failure: state.last.clone(),
                ended: None,
                warnings: state.warnings.iter().cloned().collect(),
                log_failed: state.log_failed,
            }
        };
        if let Some(run) = status.busy {
            status.questions.extend(children(run));
        }
        *cache = Some((version, status.clone()));
        (version, status)
    }
    /// How many times the shared status was built, for tests.
    #[cfg(test)]
    pub(crate) fn builds(&self) -> usize {
        self.builds.load(Ordering::Relaxed)
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.warming.stop();
        // At strong-count zero no operation can upgrade this owner. Closing the mailbox
        // lets its resident drop the host even when Drop runs on that very thread, so
        // cleanup is never dispatched and awaited by itself.
        self.resident
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        let machine = self
            .machine
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        if machine.servers.is_none() {
            return;
        }
        // Registry removal first retires idle owners, and Registry destruction transfers
        // the remaining owners to its one cleanup worker. A standalone unit owner uses this
        // cooperative fallback, and no worker is joined.
        self.shutdown();
    }
}
impl State {
    fn commands_waiting(&self) -> bool {
        !self.reads.is_empty()
            || !self.acknowledgements.queued.is_empty()
            || self.admissions.busy_queued().is_some()
    }
    /// Whether the run is being stopped: by its own stop, its child stop, or its
    /// parent's link.
    fn cancelling(&self) -> bool {
        self.handle.as_ref().is_some_and(RunControl::stopped) || self.unlinked()
    }
    /// Its parent stopped this child run, or let it go.
    fn unlinked(&self) -> bool {
        (self.child.as_ref()).is_some_and(|child| child.result.is_none() && child.stopping)
            || (self.link.as_ref()).is_some_and(|link| link.flag.load(Ordering::Acquire))
    }
    fn parent_cancelled(&self, pin: Option<&Pin>) -> bool {
        let Some(pin) = pin else { return false };
        self.child.as_ref().is_some_and(|child| {
            child.interval == pin.interval
                && child.result.is_none()
                && (child.stopping || pin.link.flag.load(Ordering::Acquire))
        })
    }
    fn finish_child(&mut self, interval: u64, result: Result<Outcome>) {
        if let Some(child) = self
            .child
            .as_mut()
            .filter(|child| child.interval == interval && child.result.is_none())
        {
            child.result = Some(result);
        }
    }

    #[cfg(test)]
    fn initial(&self) -> Option<&Prompt> {
        self.pending
            .iter()
            .find(|p| self.launch.as_ref() == Some(&p.id()))
    }
    #[cfg(test)]
    fn set_initial(&mut self, input: Option<Prompt>) {
        self.pending
            .retain(|p| self.launch.as_ref() != Some(&p.id()));
        self.launch = input.as_ref().map(Prompt::id);
        if let Some(input) = input {
            self.pending.push_front(input);
        }
    }
    #[cfg(test)]
    fn set_waiting(&mut self, inputs: VecDeque<Prompt>) {
        self.pending
            .retain(|p| self.launch.as_ref() == Some(&p.id()));
        self.pending.extend(inputs);
    }
    fn waiting(&self) -> impl Iterator<Item = &Prompt> {
        self.pending
            .iter()
            .filter(|p| self.launch.as_ref() != Some(&p.id()))
    }

    fn consumed(&mut self, id: &lh_engine::input::Id, end: u64) {
        let parent = self
            .pending
            .iter()
            .position(|p| &p.id() == id)
            .and_then(|position| self.pending.remove(position))
            .is_some_and(|p| p.parent);
        if self.launch.as_ref() == Some(id) {
            self.launch = None;
        }
        self.inserting = None;
        self.log_end = Some(end);
        if parent && let Some(child) = &mut self.child {
            child.delivered = Some(end);
        }
    }

    fn acknowledgement(&self, client: &str, generation: u64) -> Result<Vec<Receipt>> {
        let view = self.views.get(client).ok_or(Error::new("RuntimeView"))?;
        if generation == 0 || generation == view.returned_acknowledged {
            return Ok(Vec::new());
        }
        let offer = view
            .offer
            .as_ref()
            .filter(|offer| offer.generation == generation && offer.epoch == self.recovery_epoch)
            .ok_or(Error::new("RecoveryObsolete"))?;
        Ok(offer.inputs.clone())
    }
    /// Projection-only fixtures do not own a journal. Production always uses
    /// Session::acknowledge and the resident engine's sync before retirement.
    #[cfg(test)]
    fn acknowledge(&mut self, client: &str, generation: u64) -> Result<bool> {
        let inputs = self.acknowledgement(client, generation)?;
        if inputs.is_empty() {
            return Ok(false);
        }
        self.returned.retain(|r| !inputs.contains(&r.receipt));
        self.returned_bytes = self.returned.iter().map(|r| r.text.len()).sum();
        let view = self.views.get_mut(client).expect("validated view");
        view.offer = None;
        view.returned_acknowledged = generation;
        Ok(true)
    }
    fn recover(&mut self, client: &str, claim: bool) -> Result<Vec<Returned>> {
        let view = self.views.get(client).ok_or(Error::new("RuntimeView"))?;
        if view.receiver == Receiver::Passive {
            return Ok(Vec::new());
        }
        if view.offer.is_none() {
            let orphan = claim && view.receiver == Receiver::Terminal;
            let inputs: Vec<_> = self
                .returned
                .iter()
                .filter(|r| {
                    !r.parent
                        && (r.recipient.as_deref() == Some(client)
                            || (orphan && r.recipient.is_none()))
                })
                .map(|r| r.receipt.clone())
                .collect();
            if inputs.is_empty() {
                return Ok(Vec::new());
            }
            let generation = next(&NEXT_DELIVERY, "RecoveryGenerationLimit")?;
            for recovery in &mut self.returned {
                if inputs.contains(&recovery.receipt) {
                    recovery.recipient = Some(client.into());
                }
            }
            let view = self.views.get_mut(client).expect("attached view");
            view.returned_through = generation;
            view.offer = Some(Offer {
                generation,
                epoch: self.recovery_epoch,
                inputs,
            });
        }
        let offer = self.views[client].offer.as_ref().expect("frozen offer");
        Ok(offer
            .inputs
            .iter()
            .filter_map(|id| self.returned.iter().find(|r| r.receipt == *id))
            .map(|r| r.returned(offer.generation))
            .collect())
    }
    fn question(&mut self, question: Question) -> Result<()> {
        let bytes = json::encode(&question, QUESTION_BYTES)
            .map_err(|_| Error::new(Error::RUNTIME_QUESTION_LIMIT))?
            .len();
        if self.questions.len() >= QUESTIONS || self.question_bytes + bytes > QUESTION_BYTES {
            return Err(Error::new(Error::RUNTIME_QUESTION_LIMIT));
        }
        let charge = self
            .budget
            .as_ref()
            .map(|budget| budget.reserve(bytes))
            .transpose()?;
        self.question_bytes += bytes;
        self.questions.insert(
            question.id,
            Pending {
                question,
                bytes,
                _charge: charge,
                reply: None,
            },
        );
        Ok(())
    }
    /// Publishes `event`, and a record's end sets the log end to `log_end`.
    fn event(&mut self, event: Event, log_end: u64) -> Result<()> {
        if let Event::Warning { content } = &event {
            // No file may hold a warning: it can echo the provider's words.
            self.warn(content.clone())?;
        }
        if matches!(&event, Event::Record(_)) {
            // Input retirement is a separate identity-based acknowledgement.
            self.log_end = Some(log_end);
        }
        Ok(())
    }
    /// The one thing no file may hold: a warning can echo what the provider said or what was
    /// asked. Memory only, bounded, never on disk.
    fn warn(&mut self, content: String) -> Result<()> {
        let sequence = next(&NEXT_WARNING, "RuntimeEventLimit")?;
        self.warnings.push_back((sequence, content));
        while self.warnings.len() > REPLAY_COUNT {
            self.warnings.pop_front();
        }
        Ok(())
    }
    fn project_returned(&mut self, prompts: VecDeque<Prompt>) {
        for prompt in prompts {
            // Admission reserves these limits; recovery never truncates text.
            assert!(self.returned.len() < RETURNED);
            assert!(self.returned_bytes + prompt.text.len() <= RETURNED_BYTES);
            self.returned_bytes += prompt.text.len();
            let recipient = prompt.recipient.filter(|view| {
                self.views
                    .get(view)
                    .is_some_and(|v| v.receiver != Receiver::Passive)
            });
            self.returned.push_back(Prompt {
                recipient,
                ..prompt
            });
        }
    }
}

// One question table: the presentation, budget and one-shot reply are one entry.
static NEXT_QUESTION: AtomicU64 = AtomicU64::new(0);
#[derive(Clone)]
struct RunControl(Arc<Control>);
struct Control {
    run: u64,
    flag: Arc<lh_host::cancel::Flag>,
    closed: std::sync::atomic::AtomicBool,
    state: Weak<Mutex<State>>,
    signal: Weak<Signal>,
    progress: Weak<crate::progress::Progress>,
}
impl RunControl {
    fn new(
        run: u64,
        state: &Arc<Mutex<State>>,
        signal: &Arc<Signal>,
        progress: &Arc<crate::progress::Progress>,
    ) -> Self {
        Self(Arc::new(Control {
            run,
            flag: Arc::new(lh_host::cancel::Flag::new(false)),
            closed: std::sync::atomic::AtomicBool::new(false),
            state: Arc::downgrade(state),
            signal: Arc::downgrade(signal),
            progress: Arc::downgrade(progress),
        }))
    }
    fn flag(&self) -> &lh_host::cancel::Flag {
        &self.0.flag
    }
    fn stopped(&self) -> bool {
        self.0.flag.load(Ordering::Acquire)
    }
    fn stop(&self) {
        if let Some(progress) = self.0.progress.upgrade() {
            progress.phase(self.0.run, lh_core::status::Phase::Stopping, None);
        }
        self.0.flag.store(true, Ordering::Release);
        self.close();
    }
    fn close(&self) {
        self.0.closed.store(true, Ordering::Release);
        let Some(state) = self.0.state.upgrade() else {
            return;
        };
        let pending = {
            let mut state = lock(&state);
            let ids: Vec<_> = state
                .questions
                .iter()
                .filter(|(_, pending)| pending.question.run == self.0.run)
                .map(|(id, _)| *id)
                .collect();
            let mut pending = Vec::new();
            for id in ids {
                if let Some(p) = state.questions.remove(&id) {
                    state.question_bytes -= p.bytes;
                    pending.push(p);
                }
            }
            pending
        };
        for pending in pending {
            if let Some(reply) = pending.reply {
                let _ = reply.try_send(Err(Error::new(Error::CANCELLED)));
            }
        }
        if let Some(signal) = self.0.signal.upgrade() {
            signal.bump();
        }
    }
    fn answer(&self, id: u64, approval: Approval) -> bool {
        if self.stopped() || self.0.closed.load(Ordering::Acquire) {
            return false;
        }
        let Some(state) = self.0.state.upgrade() else {
            return false;
        };
        let pending = {
            let mut state = lock(&state);
            if state
                .questions
                .get(&id)
                .is_none_or(|p| p.question.run != self.0.run)
            {
                return false;
            }
            let pending = state.questions.remove(&id).expect("checked question");
            state.question_bytes -= pending.bytes;
            pending
        };
        let accepted = !self.stopped();
        if let Some(reply) = pending.reply {
            let _ = reply.try_send(if accepted {
                Ok(approval)
            } else {
                Err(Error::new(Error::CANCELLED))
            });
        }
        if let Some(signal) = self.0.signal.upgrade() {
            signal.bump();
        }
        accepted
    }
    fn ask(
        &self,
        request: &lh_engine::tools::Request,
        why: &str,
    ) -> Result<(u64, std::sync::mpsc::Receiver<Result<Approval>>)> {
        lh_host::cancel::check(self.flag())?;
        #[cfg(test)]
        {
            let panic = self
                .0
                .state
                .upgrade()
                .is_some_and(|state| lock(&state).panic_on_ask);
            if panic {
                panic!("engine approval unwind");
            }
        }
        let id = next(&NEXT_QUESTION, "ApprovalIdLimit")?;
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let state = self
            .0
            .state
            .upgrade()
            .ok_or(Error::new("RuntimeUnavailable"))?;
        {
            let mut state = lock(&state);
            if self.0.closed.load(Ordering::Acquire) || self.stopped() {
                return Err(Error::new(Error::CANCELLED));
            }
            state.question(super::question(id, self.0.run, request, None, why.into()))?;
            state
                .questions
                .get_mut(&id)
                .expect("inserted question")
                .reply = Some(send);
        }
        if let Some(signal) = self.0.signal.upgrade() {
            signal.bump();
        }
        Ok((id, receive))
    }
}
pub(crate) struct Mailbox {
    effect_version: u64,
    reported: Arc<AtomicU64>,
    owner: Arc<Session>,
    run: Run,
    clock: Clock,
    interactive: bool,
    final_end: Option<Finished>,
}
impl Mailbox {
    pub(crate) fn fenced(&self, inputs: &[u64]) {
        let mut state = lock(&self.owner.state);
        for prompt in &mut state.pending {
            if inputs.contains(&prompt.receipt.input) {
                prompt.fenced = true;
            }
        }
    }
    pub(crate) fn loaded(&self, history: &lh_core::history::History, end: u64) {
        self.owner.project_recovery(
            history.inputs.pending().cloned().collect(),
            end,
            history.epoch,
        );
    }
    pub(crate) fn validated_acknowledgements(
        &mut self,
        history: &lh_core::history::History,
        current: Result<bool>,
    ) -> Vec<lh_engine::admission::Acknowledgement> {
        let mut valid = Vec::new();
        for command in self.owner.acknowledgements() {
            let result = current.clone().and_then(|current| {
                if !current {
                    return Err(Error::new("RecoveryObsolete"));
                }
                self.owner.validate_ack(command.route, history)
            });
            match result {
                Ok(()) => valid.push(command),
                Err(error) => self.owner.acknowledged(command.route, Err(error), 0),
            }
        }
        valid
    }
    pub(crate) fn acknowledgements(&mut self) -> Vec<lh_engine::admission::Acknowledgement> {
        self.owner.acknowledgements()
    }
    pub(crate) fn acknowledged(&mut self, route: u64, result: Result<()>, end: u64) {
        self.owner.acknowledged(route, result, end);
    }
    pub(crate) fn log_failed(&self) {
        lock(&self.owner.state).log_failed = true;
        self.owner.signal.bump();
    }
    pub(crate) fn before_idle(&mut self) {
        // Tests inject last-boundary admissions before this transaction seals them, and
        // callbacks run without the hook or admission locks held.
        #[cfg(test)]
        {
            let before = lock(&self.owner.before_finish).take();
            if let Some(before) = before {
                before();
            }
        }
    }
    pub(crate) fn admissions(&mut self) -> Vec<lh_engine::admission::Command> {
        let mut state = lock(&self.owner.state);
        let mut commands = Vec::new();
        for _ in 0..16 {
            let Some(position) = state.admissions.busy_queued() else {
                break;
            };
            commands.push(
                state
                    .admissions
                    .queued
                    .remove(position)
                    .expect("queued command")
                    .1,
            );
        }
        commands
    }
    pub(crate) fn initial(
        &mut self,
        key: &lh_core::input::Key,
    ) -> Option<lh_engine::admission::Command> {
        let mut state = lock(&self.owner.state);
        let position = state
            .admissions
            .queued
            .iter()
            .position(|(_, command)| command.key == *key)?;
        Some(
            state
                .admissions
                .queued
                .remove(position)
                .expect("initial command")
                .1,
        )
    }
    pub(crate) fn admission_guard(&self, id: u64) -> Result<()> {
        let machine = lock(&self.owner.machine);
        let state = lock(&self.owner.state);
        let route = state
            .admissions
            .routes
            .get(&id)
            .ok_or(Error::new("AdmissionRoute"))?;
        if route.scripted && !route.initial {
            return Err(Error::new("SessionBusy"));
        }
        if state.shutting_down
            || state.finishing
            || self.run.handle.stopped()
            || state.parent_cancelled(machine.pin.as_ref())
        {
            return Err(Error::new("RuntimeStopping"));
        }
        if if route.initial {
            route.expected.is_some()
        } else {
            state.busy != route.expected
        } {
            return Err(Error::new("RuntimeChanged"));
        }
        Ok(())
    }
    pub(crate) fn receipt(
        &mut self,
        id: u64,
        result: Result<u64>,
        end: Option<u64>,
        fresh: bool,
        pending: Option<&lh_core::input::Pending>,
    ) {
        let mut state = lock(&self.owner.state);
        let route = if id == 0 {
            None
        } else {
            state.admissions.remove(id)
        };
        if id != 0 && route.is_none() {
            return;
        }
        let result = result.map(|input| {
            let pending = pending.expect("successful admission has pending ledger identity");
            let receipt = Receipt {
                input,
                client: pending.client.clone(),
                id: pending.id,
            };
            if fresh && !state.pending.iter().any(|p| p.receipt.input == input) {
                state.pending.push_back(Prompt {
                    recipient: route.as_ref().map(|r| r.view.clone()),
                    receipt: receipt.clone(),
                    text: pending.text.clone(),
                    parent: matches!(pending.origin, lh_core::record::InputOrigin::Parent { .. }),
                    fenced: pending.fenced,
                });
            }
            if id == 0
                && matches!(pending.origin, lh_core::record::InputOrigin::Parent { .. })
                && let Some(child) = &mut state.child
            {
                child.admitted.get_or_insert_with(|| receipt.clone());
            }
            let initial = route.as_ref().is_none_or(|r| r.initial);
            let log_end = if initial {
                self.run.seen
            } else {
                end.or(state.log_end)
            };
            if let Some(end) = end {
                state.log_end = Some(end);
            }
            Admission {
                receipt: Some(receipt),
                run: route.as_ref().map_or(self.run.id, |r| r.run),
                queued: !initial,
                log_end,
            }
        });
        drop(state);
        if let Some(route) = route {
            let _ = route.reply.try_send(result.map(AdmitReply::Admitted));
        }
        self.owner.signal.bump();
    }
    /// Engine unwind uses the same nonjoining cancellation as Stop, including captured child
    /// work and pending approvals. Failure publication stays RuntimeEngineFailed: this is
    /// teardown, not a new user intent.
    pub(crate) fn cancel_effects(&self) {
        if let Some(registry) = self.owner.registry.upgrade() {
            registry.halt(&self.owner, self.run.id);
        } else {
            self.run.handle.stop();
        }
    }
    pub(crate) fn child_signal(&self) -> Arc<Signal> {
        self.owner.signal.clone()
    }
    /// Probe completion wakes its effect waiter without fabricating a child or parent change that
    /// would immediately re-trigger the child watch.
    pub(crate) fn probe_wake(&self) -> Arc<dyn Fn() + Send + Sync> {
        let signal = self.owner.signal.clone();
        Arc::new(move || signal.nudge())
    }
    /// Work that ends a child wait. A `stopped` run's wait is not ended by the stop it already
    /// had.
    pub(crate) fn child_work(&self, stopped: bool) -> bool {
        let state = lock(&self.owner.state);
        state.commands_waiting()
            || state.send_now == Some(self.run.id)
            || (!stopped && self.run.handle.stopped())
            || state.shutting_down
    }
    pub(crate) fn effect_wake(&self) -> Arc<dyn Fn() + Send + Sync> {
        let signal = self.owner.signal.clone();
        Arc::new(move || signal.bump())
    }
    #[cfg(test)]
    pub(crate) fn before_post_poll(&mut self, wait_full: impl FnOnce()) {
        let probe = lock(&self.owner.post_unwind).take();
        if let Some(probe) = probe {
            if probe.full {
                wait_full();
            }
            probe.reached.send(()).unwrap();
            probe.unwind.recv_timeout(lh_testkit::HANG).unwrap();
            panic!("native POST consumer unwind");
        }
    }
    pub(crate) fn effect_observe(&mut self) {
        #[cfg(test)]
        {
            let unwind = lock(&self.owner.effect_unwind).take();
            if let Some(unwind) = unwind {
                unwind();
            }
        }
        self.effect_version = self.owner.signal.engine_version();
    }
    pub(crate) fn effect_wait(&self) {
        // Commands are checked as well as the captured effect version, because an admission can
        // arrive after the engine drained commands but before poll_post.
        if !lock(&self.owner.state).commands_waiting() {
            self.owner.signal.wait_change(self.effect_version);
        }
    }

    pub(crate) fn interactive(&self) -> bool {
        self.interactive
    }
    pub(crate) fn next(&mut self, at: lh_engine::host::Boundary) -> lh_engine::host::Inbox {
        if let lh_engine::host::Boundary::Until(until) = at {
            let version = self.owner.signal.engine_version();
            let pending = {
                let state = lock(&self.owner.state);
                !state.reads.is_empty()
                    || !state.admissions.queued.is_empty()
                    || !state.acknowledgements.queued.is_empty()
            };
            if !pending {
                self.clock
                    .wait_until(until, |wait| self.owner.signal.wait_engine(version, wait));
            }
        }
        let machine = lock(&self.owner.machine);
        let mut state = lock(&self.owner.state);
        let idle = matches!(at, lh_engine::host::Boundary::Idle { .. });
        if idle {
            state.finishing = true;
        }
        let inputs = match at {
            lh_engine::host::Boundary::Idle { .. }
            | lh_engine::host::Boundary::Step
            | lh_engine::host::Boundary::Child { .. } => {
                state.waiting().map(|p| p.receipt.input).collect()
            }
            lh_engine::host::Boundary::Until(_) => Vec::new(),
        };
        let parent = state.parent_cancelled(machine.pin.as_ref());
        let intent = if state.send_now == Some(self.run.id) {
            lh_engine::input::Intent::Force
        } else if self.run.handle.stopped() || parent {
            lh_engine::input::Intent::Stop
        } else {
            lh_engine::input::Intent::Run
        };
        lh_engine::host::Inbox {
            inputs,
            intent,
            settings: None,
            close: state.shutting_down || parent,
        }
    }
    pub(crate) fn delivering(&mut self, id: &lh_engine::input::Id) -> Result<()> {
        // This keeps the same lock order as send_now: a Force wins before insertion, or the
        // insertion claims its fence. No lock crosses journal I/O.
        let machine = lock(&self.owner.machine);
        let mut state = lock(&self.owner.state);
        if state.shutting_down
            || state.send_now == Some(self.run.id)
            || self.run.handle.stopped()
            || state.parent_cancelled(machine.pin.as_ref())
        {
            return Err(Error::new(Error::CANCELLED));
        }
        if state.inserting.is_some() || !state.pending.iter().any(|p| p.id() == *id) {
            return Err(Error::new(Error::CANCELLED));
        }
        state.inserting = Some(id.clone());
        Ok(())
    }
    pub(crate) fn consumed(&mut self, id: &lh_engine::input::Id, end: u64) {
        lock(&self.owner.state).consumed(id, end);
    }
    pub(crate) fn ask(
        &mut self,
        request: &lh_engine::tools::Request,
        why: &str,
    ) -> Result<Option<(u64, std::sync::mpsc::Receiver<Result<Approval>>)>> {
        if !self.interactive {
            return Ok(None);
        }
        self.run.handle.ask(request, why).map(Some)
    }
    pub(crate) fn transition(
        &mut self,
        end: &lh_engine::input::Completion,
        next: Option<&lh_engine::input::Accepted>,
        forced: bool,
    ) -> Result<Option<turn::Rebind>> {
        self.run.handle.close();
        let log_end = if end.recorded {
            Some(self.reported.load(Ordering::Acquire))
        } else {
            lock(&self.owner.state).log_end.or(self.run.seen)
        };
        let end = Finished {
            run: self.run.id,
            recorded: end.recorded,
            done: Some(end.done.clone()),
            diagnostic: end.result.as_ref().err().map(crate::diagnostic),
            outcome: end.result.as_ref().ok().copied(),
            error: end.result.as_ref().err().map(|e| e.name().into()),
            log_end,
            sequence: 0,
        };
        // Final idle publication waits for run and effect cleanup. The engine and journal remain on
        // this resident thread, and follow-ups need no handoff.
        if next.is_none() {
            self.final_end = Some(end);
            return Ok(None);
        }
        let continued = self
            .owner
            .publish(&mut self.run, end.clone(), next, forced, false);
        if continued.is_none() {
            self.final_end = Some(end);
            return Ok(None);
        }
        Ok(Some((
            self.run.id,
            self.run.seen,
            self.run.handle.0.flag.clone(),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{config_at, never_executed, without_shell};
    use lh_core::conversation::{Message, Role};
    use lh_testkit::{HANG, Peer, chat, response, tempdir};
    use serde_json::json;
    use std::{fs, path::Path, sync::atomic::AtomicBool, thread, time::Instant};
    const REPLAY_BYTES: usize = 2 * 1024 * 1024;
    fn log_len(path: &Path) -> u64 {
        fs::metadata(path.join(LOG)).map_or(0, |meta| meta.len())
    }
    fn views(owner: &Session, names: &[&str]) {
        for name in names {
            owner.attach(name, None).unwrap();
            owner.receive(name).unwrap();
        }
    }
    fn key(client: &str, id: u64) -> lh_core::input::Key {
        lh_core::input::Key {
            client: client.into(),
            id,
        }
    }
    fn route(key: lh_core::input::Key, bytes: usize) -> AdmissionRoute {
        let (reply, _) = std::sync::mpsc::sync_channel(1);
        AdmissionRoute {
            view: "view".into(),
            key,
            bytes,
            expected: None,
            initial: false,
            scripted: false,
            run: 1,
            reply,
        }
    }
    #[test]
    fn a_key_collision_never_removes_the_other_route() {
        let mut admissions = Admissions::default();
        let held = key("client", 1);
        let first = admissions
            .push("first".into(), 0, route(held.clone(), 5))
            .unwrap();
        let second = admissions.push("second".into(), 0, route(held, 6)).unwrap();
        assert_eq!((first, second), (1, 2));
        assert_eq!(admissions.remove(second).unwrap().bytes, 6);
        assert_eq!(admissions.routes.len(), 1);
        assert_eq!(admissions.queued.len(), 1);
        assert_eq!(admissions.queued[0].0, first);
        assert_eq!(admissions.queued[0].1.text, "first");
        assert_eq!(admissions.bytes, 5);
    }
    fn order(task: Task, seen: Option<u64>, expected: Option<u64>, scripted: bool) -> Admit {
        let name = None;
        Admit {
            task,
            seen,
            expected,
            scripted,
            name,
        }
    }
    fn prompt_admit(text: &str, seen: Option<u64>, expected: Option<u64>) -> Admit {
        order(Task::Prompt(text.into()), seen, expected, false)
    }
    fn unanswered<T>(receiver: &std::sync::mpsc::Receiver<T>) {
        let empty = std::sync::mpsc::TryRecvError::Empty;
        assert!(matches!(receiver.try_recv(), Err(error) if error == empty));
    }
    fn folded(path: &Path) -> lh_core::history::History {
        session::history(path, &lh_host::cancel::Flag::new(false)).unwrap()
    }
    fn facts(owner: &Session) -> Box<lh_core::projection::Facts> {
        let reply = owner.read(lh_core::projection::Read::Facts).unwrap();
        let lh_core::projection::Reply::Facts(facts) = reply else {
            panic!("facts")
        };
        facts
    }
    fn st(owner: &Session, view: &str) -> Status {
        owner.status(view, 0, 0, false).unwrap()
    }
    fn entries(dir: &Path) -> Vec<serde_json::Value> {
        lh_testkit::records(&dir.join(LOG))
    }
    fn count(records: &[serde_json::Value], kind: &str) -> usize {
        records.iter().filter(|r| r["type"] == kind).count()
    }
    fn registry(root: &Path) -> Arc<Registry> {
        Registry::new(Some(root.join("sessions")), Clock::test(None), true).unwrap()
    }
    fn opened(path: PathBuf, root: &Path) -> Arc<Session> {
        Session::new(path, root.join("sessions"), Clock::test(None))
    }
    fn settings(name: Option<String>, profile: String) -> Settings {
        let (effort, shell) = (None, None);
        Settings {
            name,
            profile,
            effort,
            shell,
        }
    }
    fn renamed(base: &Settings, name: &str) -> Settings {
        let name = Some(name.into());
        Settings {
            name,
            shell: None,
            ..base.clone()
        }
    }
    fn sh_header() -> lh_core::record::Header {
        let shell = vec!["/bin/sh".into(), "-c".into()].try_into().unwrap();
        lh_core::record::Header {
            shell,
            created_ms: 0,
        }
    }

    /// What a view reads, from `status` alone, in the shape these tests check: the run ends
    /// after run `after` (the last run end, which status keeps), and this view's delivery
    /// cursor. The authority's loop maintains its owners; here the reader stands in for it
    /// first.
    struct Update {
        questions: Vec<Question>,
        finished: Vec<Finished>,
        returned: Vec<Returned>,
        pending: Vec<Receipt>,
        busy: Option<u64>,
        log_end: Option<u64>,
        finished_cursor: u64,
        returned_cursor: u64,
        status: Status,
    }
    fn update(session: &Session, client: &str, after: u64, status: Status) -> Update {
        let whole = status.clone();
        let finished: Vec<Finished> = (status.failure.into_iter())
            .filter(|end| end.run > after)
            .map(|end| Finished {
                run: end.run,
                recorded: end.recorded,
                done: end.done,
                diagnostic: end.diagnostic,
                outcome: end.outcome,
                error: end.error,
                log_end: status.seen,
                sequence: 0,
            })
            .collect();
        let finished_cursor = finished.last().map_or(after, |end| end.run);
        let returned_cursor = lock(&session.state)
            .views
            .get(client)
            .map_or(0, |view| view.returned_through);
        Update {
            questions: status.questions,
            finished,
            returned: status.returned,
            pending: status.queued,
            busy: status.busy,
            log_end: status.seen,
            finished_cursor,
            returned_cursor,
            status: whole,
        }
    }
    fn submit(
        session: &Arc<Session>,
        client: &str,
        id: u64,
        text: &str,
        seen: Option<u64>,
        expected: Option<u64>,
        launch: &Launch,
    ) -> Result<Admission> {
        session.admit(client, id, prompt_admit(text, seen, expected), launch)
    }
    fn owner_at(root: &Path) -> Arc<Session> {
        opened(root.join("session"), root)
    }
    fn viewed(root: &Path) -> Arc<Session> {
        let session = owner_at(root);
        views(&session, &["view"]);
        session
    }
    fn foreign_end(run: u64, recorded: bool, log_end: Option<u64>) -> Finished {
        Finished {
            run,
            recorded,
            done: None,
            diagnostic: None,
            outcome: Some(Outcome::Completed),
            error: None,
            log_end,
            sequence: 0,
        }
    }
    #[test]
    fn publishing_a_foreign_run_repairs_and_returns_to_idle() {
        let tmp = tempdir();
        let session = viewed(tmp.path());
        let mut run = session.target(999, Some(0));
        {
            let mut state = lock(&session.state);
            state.finishing = true;
            state.send_now = Some(7);
            state.inserting = Some(key("view", 1));
            state.launch = Some(key("view", 2));
            state.restarted = Some(8);
            state.question_bytes = 9;
            state.pending.push_back(prompt(1, "queued"));
            state.log_end = Some(3);
        }
        let end = foreign_end(999, true, Some(42));
        assert!(session.publish(&mut run, end, None, false, true).is_none());
        let state = lock(&session.state);
        assert!(state.busy.is_none());
        assert!(!state.finishing);
        assert!(state.send_now.is_none());
        assert!(state.inserting.is_none());
        assert!(state.launch.is_none());
        assert!(state.restarted.is_none());
        assert_eq!(state.question_bytes, 0);
        assert_eq!(state.pending.len(), 1);
        assert_eq!(state.pending[0].text.as_ref(), "queued");
        assert_eq!(state.log_end, Some(42));
        let failure = state.last.as_ref().unwrap();
        assert_eq!(failure.run, 999);
        assert!(failure.recorded);
        assert_eq!(failure.error.as_deref(), Some("RuntimeEngineFailed"));
        assert_eq!(failure.outcome, None);
        assert!(failure.done.is_none());
    }
    #[test]
    fn a_second_idle_publication_reports_the_foreign_run() {
        let tmp = tempdir();
        let session = viewed(tmp.path());
        let mut run = session.target(999, Some(0));
        assert!(
            session
                .publish(&mut run, foreign_end(999, false, None), None, false, true)
                .is_none()
        );
        assert!(
            session
                .publish(&mut run, foreign_end(999, false, None), None, false, true)
                .is_none()
        );
        let state = lock(&session.state);
        assert!(state.busy.is_none());
        assert_eq!(state.last.as_ref().unwrap().run, 999);
    }
    #[test]
    fn a_pending_prompt_survives_a_publish_repair() {
        let tmp = tempdir();
        let session = viewed(tmp.path());
        lock(&session.state)
            .pending
            .push_back(prompt(1, "queued after the lost run"));
        let mut run = session.target(999, Some(0));
        assert!(
            session
                .publish(&mut run, foreign_end(999, false, None), None, false, true)
                .is_none()
        );
        let state = lock(&session.state);
        assert_eq!(state.pending.len(), 1);
        assert_eq!(state.pending[0].text.as_ref(), "queued after the lost run");
    }
    #[test]
    fn a_foreign_completion_does_not_clobber_a_live_run() {
        let tmp = tempdir();
        let session = viewed(tmp.path());
        let _idle = SyntheticIdleOnPanic(&session);
        let live = session.target(7, Some(0));
        {
            let mut state = lock(&session.state);
            state.busy = Some(7);
            state.handle = Some(live.handle.clone());
            state.pending.push_back(prompt(1, "live prompt"));
        }
        let mut foreign = session.target(999, Some(0));
        assert!(
            session
                .publish(
                    &mut foreign,
                    foreign_end(999, false, None),
                    None,
                    false,
                    true
                )
                .is_none()
        );
        let state = lock(&session.state);
        assert_eq!(state.busy, Some(7));
        assert!(state.handle.is_some());
        assert_eq!(state.pending.len(), 1);
        assert_eq!(state.pending[0].text.as_ref(), "live prompt");
        assert!(state.last.is_none());
        drop(state);
        lock(&session.state).busy = None;
    }
    fn tick(owner: &Session) {
        owner.maintain();
        if owner.busy().is_none() {
            owner.resident_facts();
        }
    }
    fn started_log(path: &Path, cfg: &Config) -> session::Session {
        let shell = cfg.shell.clone().unwrap();
        let header = lh_core::record::Header {
            shell,
            created_ms: 0,
        };
        log_at(path, header, lh_config::settings::frame(cfg, &[]))
    }
    fn log_at(
        path: &Path,
        header: lh_core::record::Header,
        frame: lh_core::record::Frame,
    ) -> session::Session {
        let (mut log, _) = session::Session::open(path).unwrap();
        log.start(header, frame).unwrap();
        log
    }
    fn client_of(view: &str) -> String {
        lh_core::digest::hex(&lh_host::file::sha256(view.as_bytes())[..8])
    }
    /// A last-boundary fixture submits an uncommitted command, never calls Engine recursively and
    /// never waits for/acknowledges RAM acceptance.
    fn queue_at_boundary(session: &Arc<Session>, client: &str, id: u64, text: &str) {
        let machine = lock(&session.machine);
        let mut state = lock(&session.state);
        let run = state.busy.expect("active boundary");
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let route = AdmissionRoute {
            view: client.into(),
            key: key(&client_of(client), id),
            bytes: text.len(),
            expected: Some(run),
            initial: false,
            scripted: false,
            run,
            reply: send,
        };
        let at = machine.clock.wall_ms();
        state.admissions.push(text.into(), at, route).unwrap();
        unanswered(&receive);
        // Deliberately lose the reply. Durably accepted work must still run or
        // be returned, independently of whether its transport receiver exists.
    }
    fn projection_ack(session: &Session, client: &str, through: u64) -> Result<()> {
        if lock(&session.state).acknowledge(client, through)? {
            session.signal.bump();
        }
        Ok(())
    }
    fn projection_poll(
        session: &Session,
        client: &str,
        after: u64,
        returned: u64,
    ) -> Result<Update> {
        projection_poll_claim(session, client, after, returned, true)
    }
    fn projection_poll_claim(
        session: &Session,
        client: &str,
        after: u64,
        returned: u64,
        claim: bool,
    ) -> Result<Update> {
        projection_ack(session, client, returned)?;
        poll_claim(session, client, after, 0, claim)
    }
    fn returned_texts(session: &Session, client: &str, returned: u64) -> Vec<String> {
        let update = projection_poll(session, client, 0, returned).unwrap();
        update.returned.into_iter().map(|r| r.text).collect()
    }
    fn refused_scripted(
        session: &Arc<Session>,
        view: &str,
        id: u64,
        text: &str,
        seen: Option<u64>,
        launch: &Launch,
    ) -> Box<Failure> {
        let admit = order(Task::Prompt(text.into()), seen, None, true);
        let reply = session.admit_key_report(view, key(&client_of(view), id), admit, launch);
        let AdmitReply::Refused(failure) = reply.unwrap() else {
            panic!("preflight refusal issued a positive durable receipt");
        };
        assert!(
            session.busy().is_none(),
            "idle must precede refusal response"
        );
        failure
    }
    fn poll(session: &Session, client: &str, after: u64, returned: u64) -> Result<Update> {
        poll_claim(session, client, after, returned, true)
    }
    fn poll_claim(
        session: &Session,
        client: &str,
        after: u64,
        returned: u64,
        claim: bool,
    ) -> Result<Update> {
        session.maintain();
        let status = session.status(client, returned, 0, claim)?;
        Ok(update(session, client, after, status))
    }
    fn tree_poll(registry: &Registry, session: &Session, client: &str) -> Update {
        registry.maintain();
        let (_, status) = registry.status(session, client, 0, 0, true).unwrap();
        update(session, client, 0, status)
    }
    fn spin<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + HANG;
        loop {
            if let Some(value) = ready() {
                return value;
            }
            assert!(Instant::now() < end, "{what}");
            thread::yield_now();
        }
    }
    fn asked(session: &Session, client: &str) -> Question {
        spin("approval was not published", || {
            poll(session, client, 0, 0)
                .unwrap()
                .questions
                .into_iter()
                .next()
        })
    }
    fn sent<T: Send + 'static>(
        work: impl FnOnce() -> T + Send + 'static,
    ) -> (std::sync::mpsc::Receiver<T>, thread::JoinHandle<()>) {
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        (receive, thread::spawn(move || send.send(work()).unwrap()))
    }
    fn busy_at(
        session: &Session,
        run: u64,
        cfg: Option<Config>,
        pending: impl IntoIterator<Item = Prompt>,
    ) {
        let mut machine = lock(&session.machine);
        if cfg.is_some() {
            machine.cfg = cfg;
        }
        let mut state = lock(&session.state);
        state.busy = Some(run);
        state.pending.extend(pending);
    }
    fn asked_with(request: &lh_testkit::Captured, text: &str) -> bool {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let messages = body["messages"].as_array().unwrap();
        messages
            .iter()
            .any(|m| m["role"] == "user" && m["content"] == text)
    }
    fn before_finish(session: &Arc<Session>, hook: impl Fn(Arc<Session>) + Send + 'static) {
        let weak = Arc::downgrade(session);
        *lock(&session.before_finish) = Some(Box::new(move || hook(weak.upgrade().unwrap())));
    }
    fn cancelled_log(path: &Path, cfg: &Config, accepted: Vec<Record>, started: Vec<u64>) {
        let mut seed = started_log(path, cfg);
        for record in accepted {
            seed.append(record).unwrap();
        }
        seed.append(Record::Started {
            inputs: started,
            at_ms: 1,
        })
        .unwrap();
        seed.append(Record::done(&Err(Error::new(Error::CANCELLED)), 0))
            .unwrap();
    }
    /// A peer sending `replies` in order; request `held` first says it arrived, then waits for its
    /// release.
    fn held_peer(
        replies: Vec<Vec<u8>>,
        held: usize,
    ) -> (
        Peer,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::SyncSender<()>,
    ) {
        use std::io::Write;
        let (arrived, arrival) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let peer = Peer::serve(replies.len(), move |n, stream| {
            if n == held {
                arrived.send(()).unwrap();
                released.recv_timeout(HANG).unwrap();
            }
            let _ = stream.write_all(&replies[n]);
        });
        (peer, arrival, release)
    }
    fn chats(count: usize) -> Vec<Vec<u8>> {
        vec![response(&chat(None)); count]
    }
    fn saved(path: &Path) -> Settings {
        folded(path).settings.unwrap()
    }
    fn messages(records: &[serde_json::Value], text: &str) -> usize {
        let user =
            |r: &&serde_json::Value| r["type"] == "message" && r["message"]["content"] == text;
        records.iter().filter(user).count()
    }
    fn idle_child(tmp: &Path) -> (Arc<Registry>, Arc<Session>) {
        let registry = registry(tmp);
        lh_host::file::create_dir(&tmp.join("sessions/parent/agents")).unwrap();
        let child = registry
            .session(&tmp.join("sessions/parent/agents/c"))
            .unwrap();
        (registry, child)
    }
    fn user(text: &str) -> Message {
        Message::text(Role::User, text.into())
    }
    fn deliver(state: &mut State, id: Option<&lh_engine::input::Id>, message: Message, end: u64) {
        if let Some(id) = id {
            state.consumed(id, end);
        }
        state
            .event(
                Event::Record(Record::Message {
                    input: None,
                    message,
                }),
                end,
            )
            .unwrap();
    }
    fn texts<'a>(prompts: impl IntoIterator<Item = &'a Prompt>) -> Vec<&'a str> {
        prompts.into_iter().map(|p| p.text.as_ref()).collect()
    }
    fn receipts<'a>(prompts: impl IntoIterator<Item = &'a Prompt>) -> Vec<Receipt> {
        prompts.into_iter().map(|p| p.receipt.clone()).collect()
    }
    fn counted_work(session: &Arc<Session>) -> ((Arc<Session>, u64), Link, Arc<AtomicU64>) {
        let work = session.fixture_child();
        let ended = Arc::new(AtomicU64::new(0));
        let notify = ended.clone();
        let link = link("child", flag());
        pin(session, work.1, &link, move || {
            notify.fetch_add(1, Ordering::Relaxed);
        });
        (work, link, ended)
    }
    fn initial(run: u64, text: &str, parent: bool) -> Prompt {
        let mut initial = prompt(run, text);
        initial.parent = parent;
        initial.receipt.client = if parent { "parent" } else { "view" }.into();
        initial
    }
    fn fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: live NUL-terminated synthetic path, no retained pointer.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }
    fn edited(cfg: &Config, edit: impl FnOnce(&mut serde_json::Value)) -> Config {
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&cfg.path).unwrap()).unwrap();
        edit(&mut value);
        fs::write(&cfg.path, serde_json::to_vec(&value).unwrap()).unwrap();
        crate::test_support::loaded(&cfg.path, None)
    }
    fn admit_initial(
        owner: &Arc<Session>,
        text: &'static str,
        launch: &Launch,
    ) -> (
        std::sync::mpsc::Receiver<Result<AdmitReply>>,
        thread::JoinHandle<()>,
    ) {
        let (owner, launch) = (owner.clone(), launch.clone());
        let admit = prompt_admit(text, Some(0), None);
        sent(move || owner.admit_key_report("initial", key("0000000000000001", 1), admit, &launch))
    }
    fn refusal<T>(result: Result<T>) -> &'static str {
        result.err().expect("an error").name()
    }
    fn refused_by<T>(receiver: &std::sync::mpsc::Receiver<Result<T>>) -> &'static str {
        refusal(receiver.recv_timeout(HANG).unwrap())
    }
    fn offered(owner: &Session, view: &str) -> Vec<Returned> {
        owner.status(view, 0, 0, true).unwrap().returned
    }
    fn accepted(input: u64, text: impl Into<String>) -> Record {
        let (client, text) = ("0000000000000001".into(), text.into());
        let origin = lh_core::record::InputOrigin::View;
        Record::Accepted {
            input,
            client,
            id: input,
            text,
            origin,
            at_ms: 0,
        }
    }
    fn flag() -> Arc<lh_host::cancel::Flag> {
        Arc::new(lh_host::cancel::Flag::new(false))
    }
    fn link(label: &str, flag: Arc<lh_host::cancel::Flag>) -> Link {
        Link {
            parent: None,
            label: label.into(),
            flag,
        }
    }
    fn pin(owner: &Session, interval: u64, link: &Link, on_end: impl Fn() + Send + Sync + 'static) {
        let (link, on_end) = (link.clone(), Arc::new(on_end));
        lock(&owner.machine).pin = Some(Pin {
            interval,
            link,
            on_end,
        });
    }
    fn child_start(
        cfg: Config,
        path: &Path,
        link: Arc<lh_host::cancel::Flag>,
        label: &str,
    ) -> ChildStart {
        ChildStart {
            cfg,
            interactive: true,
            path: path.to_path_buf(),
            task: Task::Prompt("parent prompt".into()),
            origin: fixture_dispatch(),
            label: label.into(),
            link,
            on_end: Arc::new(|| {}),
        }
    }

    // Synthetic post-turn boundaries exercise the production finish step; only a real follow-up
    // needs a worker, since no preceding turn ran here.
    #[derive(Default)]
    struct Completion {
        recorded: bool,
        done: Option<Record>,
        diagnostic: Option<crate::Diagnostic>,
        outcome: Option<Outcome>,
        error: Option<String>,
        seen: Option<u64>,
    }
    fn cancelled(seen: Option<u64>) -> Completion {
        let error = Some("Cancelled".into());
        Completion {
            error,
            seen,
            ..Default::default()
        }
    }
    fn completed(seen: Option<u64>) -> Completion {
        let outcome = Some(Outcome::Completed);
        Completion {
            recorded: true,
            outcome,
            seen,
            ..Default::default()
        }
    }
    /// The production finish step of `run`; with `seed`, an eligible follow-up first has its queued
    /// input made durable. The follow-up's text, if any.
    fn conclude(
        session: &Session,
        run: &mut Run,
        stopped: bool,
        mut end: Completion,
        seed: bool,
    ) -> Option<String> {
        use lh_engine::input::Intent;
        let force = lock(&session.state).send_now == Some(run.id);
        let intent = match (force, stopped) {
            (true, _) => Intent::Force,
            (false, true) => Intent::Stop,
            (false, false) => Intent::Run,
        };
        let completion = lh_engine::input::Completion {
            result: match end.error.as_deref() {
                Some("Cancelled") => Err(Error::new(Error::CANCELLED)),
                Some(_) => Err(Error::new("RunFailed")),
                None => Ok(end.outcome.unwrap_or(Outcome::Completed)),
            },
            recorded: end.recorded,
            done: (end.done.clone()).unwrap_or_else(|| Record::done(&Ok(Outcome::Completed), 0)),
        };
        if !force {
            let mut state = lock(&session.state);
            if state.initial().is_some_and(|p| p.parent) {
                state.set_initial(None);
            }
        }
        let eligible = lh_engine::input::eligible(&completion, intent, false);
        let cfg = if seed {
            lock(&session.machine).cfg.clone()
        } else {
            None
        };
        if eligible && let Some(cfg) = cfg {
            // This fixture starts a real follow-up. Handwrite the durable Accepted
            // prefix of what stays queued; a fabricated RAM projection is not input.
            // The follow-up's own prompt is admitted as it opens, as an idle
            // admission's is: a pending one is a refused retry.
            end.seen = Some(seed_fixture_inputs(session, &cfg));
        }
        let input = (eligible.then(|| {
            lock(&session.state)
                .pending
                .iter()
                .next()
                .map(Prompt::accepted)
        }))
        .flatten();
        let finished = Finished {
            run: run.id,
            recorded: end.recorded,
            done: end.done,
            diagnostic: end.diagnostic,
            outcome: end.outcome,
            error: end.error,
            log_end: end.seen,
            sequence: 0,
        };
        session.publish(run, finished, input.as_ref(), force, true)
    }
    fn finish_fixture(session: &Arc<Session>, end: Completion, interactive: bool) {
        let id = lock(&session.state).busy.expect("fixture run");
        let mut run = session.target(id, end.seen);
        let stopped = lock(&session.state)
            .handle
            .as_ref()
            .is_some_and(RunControl::stopped);
        let Some(text) = conclude(session, &mut run, stopped, end, true) else {
            return;
        };
        let cfg = lock(&session.machine)
            .cfg
            .clone()
            .expect("fixture configuration");
        {
            let mut state = lock(&session.state);
            let launch = state.launch.clone();
            state.pending.retain(|p| Some(p.id()) != launch);
        }
        let session = session.clone();
        thread::spawn(move || {
            let host = &mut NativeHost::default();
            session.work(cfg, Task::Prompt(text), None, run, interactive, None, host)
        });
    }
    fn seed_fixture_inputs(session: &Session, cfg: &Config) -> u64 {
        let prompts: Vec<_> = lock(&session.state)
            .pending
            .iter()
            .map(|p| (p.id(), p.text.to_string()))
            .collect();
        let (mut writer, created) = session::Session::open(&session.path).unwrap();
        if created {
            let shell = cfg.shell.clone().unwrap();
            let header = lh_core::record::Header {
                shell,
                created_ms: 0,
            };
            writer
                .start(header, lh_config::settings::frame(cfg, &[]))
                .unwrap();
        } else {
            writer.load(&lh_host::cancel::Flag::new(false)).unwrap();
        }
        let mut projected = Vec::new();
        for (index, (old, text)) in prompts.into_iter().enumerate() {
            let key = if lh_core::input::valid_client(&old.client) {
                old.clone()
            } else {
                key(&client_of(&old.client), old.id)
            };
            // The prompt a follow-up launches has a valid identity, no record.
            let input = if index == 0 {
                0
            } else {
                let view = lh_core::record::InputOrigin::View;
                let inputs = &mut writer.history.inputs;
                match inputs.retry(&key.client, key.id, &text, &view).unwrap() {
                    Some(p) => p.input,
                    None => {
                        let input = inputs.next().unwrap();
                        let (client, id, origin) = (key.client.clone(), key.id, view);
                        let accepted = Record::Accepted {
                            input,
                            client,
                            id,
                            text,
                            origin,
                            at_ms: 0,
                        };
                        writer.append(accepted).unwrap();
                        input
                    }
                }
            };
            let (client, id) = (key.client, key.id);
            projected.push((old, Receipt { input, client, id }));
        }
        let end = writer.bytes();
        drop(writer);
        let mut state = lock(&session.state);
        for (old, receipt) in projected {
            if state.launch.as_ref() == Some(&old) {
                state.launch = Some(key(&receipt.client, receipt.id));
            }
            if let Some(prompt) = state.pending.iter_mut().find(|p| p.id() == old) {
                prompt.receipt = receipt;
            }
        }
        state.log_end = Some(end);
        end
    }
    // Synthetic busy runs have no worker to publish idle if an assertion
    // unwinds. Keep these regressions bounded rather than hanging in Drop.
    struct SyntheticIdleOnPanic<'a>(&'a Session);
    impl Drop for SyntheticIdleOnPanic<'_> {
        fn drop(&mut self) {
            if thread::panicking() {
                lock(&self.0.state).busy = None;
            }
        }
    }
    fn project_claim(session: &Session) -> Option<String> {
        let mut state = lock(&session.state);
        if state.send_now.is_some() || state.inserting.is_some() {
            return None;
        }
        let input = state.waiting().next()?.accepted();
        state.inserting = Some(input.id.clone());
        Some(input.text.to_string())
    }
    fn queued_run(session: &Session, texts: &[&str]) -> Run {
        let run = session.target(next_run().unwrap(), Some(0));
        let _machine = lock(&session.machine);
        let mut state = lock(&session.state);
        state.busy = Some(run.id);
        state.handle = Some(run.handle.clone());
        for (index, text) in texts.iter().enumerate() {
            state.pending.push_back(prompt(index as u64 + 1, text));
        }
        run
    }
    fn finish_run(
        session: &Session,
        run: &mut Run,
        recorded: bool,
        outcome: Option<Outcome>,
        error: Option<&str>,
    ) -> Option<String> {
        let error = error.map(str::to_owned);
        let end = Completion {
            recorded,
            outcome,
            error,
            seen: Some(0),
            ..Default::default()
        };
        let stopped = run.handle.stopped();
        conclude(session, run, stopped, end, false)
    }
    fn cancel_run(session: &Session, run: &mut Run) {
        assert_eq!(
            finish_run(session, run, false, None, Some("Cancelled")),
            None
        );
    }
    fn interval(session: &Session, run: u64, start: u64, end: u64) -> Vec<(u64, Record)> {
        use lh_core::projection::{Follow, Item};
        let mut cursor = Follow {
            log: start,
            run,
            live: 0,
            only: true,
        };
        let mut records = Vec::new();
        loop {
            let read = session.live.follow(&session.path, end, cursor, 0).unwrap();
            for item in read.items {
                if let Item::Record { end, record } = item {
                    records.push((end, record));
                }
            }
            cursor = read.cursor;
            if !read.more {
                assert_eq!(cursor.log, end);
                return records;
            }
        }
    }
    fn said(records: &[(u64, Record)], text: &str) -> bool {
        records.iter().any(|(_, record)| {
            matches!(record, Record::Message { message, .. } if message.content.as_deref() == Some(text))
        })
    }
    fn warming_owner(path: &Path) -> (Arc<Session>, Clock) {
        let cfg = config_at(path, "http://127.0.0.1:1/chat/completions");
        let clock = Clock::test(None);
        let owner = Session::new(path.join("session"), path.join("sessions"), clock.clone());
        let shell = cfg.shell.clone().unwrap();
        let header = lh_core::record::Header {
            shell,
            created_ms: clock.wall_ms(),
        };
        log_at(&owner.path, header, lh_config::settings::frame(&cfg, &[]));
        (owner, clock)
    }
    fn warm(clock: &Clock, source: u64) -> crate::record::Warm {
        crate::record::Warm {
            at_ms: clock.wall_ms(),
            phase: lh_core::warming::Phase::Idle,
            source,
            exchange: crate::record::Attempt {
                attempt: 1,
                http_status: 200,
                body_sha256: "0123456789abcdef".into(),
                ..Default::default()
            },
        }
    }
    fn warnings(owner: &Session) -> Vec<String> {
        let state = lock(&owner.state);
        state
            .warnings
            .iter()
            .map(|(_, text)| text.clone())
            .collect()
    }
    fn diagnostic_names(owner: &Session) -> Vec<String> {
        let root = owner
            .sessions
            .as_deref()
            .and_then(Path::parent)
            .or_else(|| owner.path.parent())
            .unwrap();
        fs::read_to_string(root.join("diagnostics.jsonl"))
            .unwrap()
            .lines()
            .map(|line| {
                let diagnostic: lh_core::diagnostic::Diagnostic =
                    serde_json::from_str(line).unwrap();
                diagnostic.error
            })
            .collect()
    }
    #[test]
    fn child_key_failure_preserves_child_link_and_pin_before_publication() {
        for error in ["RandomFailed", "InputIdLimit"] {
            for pinned in [false, true] {
                let tmp = tempdir();
                let cfg = config_at(tmp.path(), "https://provider.invalid/model");
                let owner = opened(tmp.path().join("child"), tmp.path());
                let previous = next_run().unwrap();
                let previous_flag = flag();
                if pinned {
                    let link = link("previous", previous_flag.clone());
                    pin(&owner, previous, &link, || {});
                    let mut state = lock(&owner.state);
                    let mut child = ChildProgress::new(previous);
                    child.result = Some(Ok(Outcome::Completed));
                    state.child = Some(child);
                    state.link = Some(link);
                    state.pinned = true;
                }
                let ended = Arc::new(AtomicBool::new(false));
                let callback = ended.clone();
                let link = flag();
                *lock(&owner.child_key_error) = Some(Error::new(error));
                let mut start = child_start(cfg, &owner.path, link.clone(), "replacement");
                (start.interactive, start.task) = (false, Task::Prompt("child input".into()));
                start.on_end = Arc::new(move || callback.store(true, Ordering::Relaxed));
                assert_eq!(owner.child(start, None).err().unwrap().name(), error);
                assert!(!ended.load(Ordering::Relaxed));
                assert!(!link.load(Ordering::Acquire));
                assert!(!previous_flag.load(Ordering::Acquire));
                let machine = lock(&owner.machine);
                let previous = pinned.then_some(previous);
                assert_eq!(machine.pin.as_ref().map(|pin| pin.interval), previous);
                let state = lock(&owner.state);
                assert_eq!(state.pinned, pinned);
                assert_eq!(state.child.as_ref().map(|child| child.interval), previous);
                if let Some(child) = &state.child {
                    assert_eq!(child.result, Some(Ok(Outcome::Completed)));
                    assert!(child.admitted.is_none());
                }
                let label = state.link.as_ref().map(|link| link.label.as_str());
                assert_eq!(label, pinned.then_some("previous"));
                assert!(state.busy.is_none() && state.handle.is_none() && state.launch.is_none());
                assert!(state.pending.is_empty() && state.admissions.routes.is_empty());
                assert!(!owner.writer.present());
                assert!(!owner.path.join(LOG).exists());
            }
        }
    }

    #[test]
    fn child_interval_tokens_never_cancel_a_replacement_or_an_unrelated_run() {
        let tmp = tempdir();
        let owner = opened(tmp.path().join("child"), tmp.path());
        let first = owner.fixture_child();
        owner.finish_child(first.1, Ok(Outcome::Completed));
        let second = owner.fixture_child();
        owner.stop_child_interval(first.1);
        assert!(!owner.child_stopped(second.1));
        assert!(owner.child_running(second.1));
        owner.stop_child_interval(second.1);
        assert!(owner.child_stopped(second.1));
        owner.finish_child(second.1, Ok(Outcome::Completed));
    }

    #[test]
    fn an_idle_tick_says_a_failed_refresh_worker_once() {
        let tmp = tempdir();
        let (owner, _clock) = warming_owner(tmp.path());
        owner.warming.panicking();
        while owner.warming.retained() {
            tick(&owner);
            std::thread::yield_now();
        }
        tick(&owner);
        assert!(warnings(&owner).is_empty());
        assert_eq!(diagnostic_names(&owner), ["WarmingWorkerFailed"]);
    }
    #[test]
    fn idle_warming_waits_for_work_and_drops_billing_a_held_log_refuses_once() {
        let tmp = tempdir();
        let (owner, clock) = warming_owner(tmp.path());
        let _idle = SyntheticIdleOnPanic(&owner);
        let before = fs::read(owner.path.join(LOG)).unwrap();
        let record = warm(&clock, 1);
        owner.warming.pend(vec![record.clone()]);
        lock(&owner.state).busy = Some(1);
        tick(&owner);
        lock(&owner.state).busy = None;
        let taken = owner.warming.take_records();
        assert_eq!(taken, vec![record.clone()], "work appends it");
        // Another writer holds the log: the billing is dropped with one
        // warning, and nothing pending keeps the owner.
        let writer = session::Session::existing(&owner.path).unwrap();
        for _ in 0..2 {
            owner.warming.pend(vec![record.clone()]);
            tick(&owner);
            assert!(owner.warming.take_records().is_empty());
        }
        assert!(warnings(&owner).is_empty());
        let evidence = fs::read_to_string(tmp.path().join("diagnostics.jsonl")).unwrap();
        assert_eq!(evidence.lines().count(), 2, "{evidence}");
        assert!(evidence.contains("SessionBusy"));
        assert!(!owner.retained());
        assert_eq!(fs::read(owner.path.join(LOG)).unwrap(), before);
        drop(writer);
        owner.warming.pend(vec![record.clone()]);
        tick(&owner);
        tick(&owner);
        let end = log_len(&owner.path);
        let records = session::range(&owner.path, before.len() as u64, end).unwrap();
        assert_eq!(records.len(), 1, "a record is appended once");
        assert!(matches!(&records[0].1, Record::Warm(saved) if saved == &record));
        assert_eq!(lock(&owner.state).log_end, Some(end));
    }
    #[test]
    fn a_damaged_log_drops_idle_billing_and_never_keeps_the_runtime() {
        let tmp = tempdir();
        let (owner, clock) = warming_owner(tmp.path());
        let mut damaged = fs::read(owner.path.join(LOG)).unwrap();
        damaged.extend_from_slice(b"not a record\n");
        fs::write(owner.path.join(LOG), &damaged).unwrap();
        owner.warming.pend(vec![warm(&clock, 1)]);
        tick(&owner);
        assert!(owner.warming.take_records().is_empty());
        assert!(warnings(&owner).is_empty());
        assert!(
            fs::read_to_string(tmp.path().join("diagnostics.jsonl"))
                .unwrap()
                .contains("persistence_error")
        );
        assert!(!owner.retained());
        assert_eq!(fs::read(owner.path.join(LOG)).unwrap(), damaged);
        let started = Instant::now();
        owner.shutdown();
        assert!(started.elapsed() < HANG, "shutdown returns");
    }
    #[test]
    fn idle_warming_keeps_what_the_log_took_and_drops_the_rest() {
        let tmp = tempdir();
        let (owner, clock) = warming_owner(tmp.path());
        let before = log_len(&owner.path);
        let first = warm(&clock, 1);
        let mut invalid = warm(&clock, 2);
        invalid.exchange.body_sha256.clear();
        owner
            .warming
            .pend(vec![first.clone(), invalid, warm(&clock, 3)]);
        tick(&owner);
        assert!(owner.warming.take_records().is_empty());
        assert!(warnings(&owner).is_empty());
        let end = log_len(&owner.path);
        let records = session::range(&owner.path, before, end).unwrap();
        assert_eq!(records.len(), 2);
        assert!(
            matches!(&records[1].1, Record::Diagnostic(diagnostic) if diagnostic.error == "InvalidRecord")
        );
        assert!(matches!(&records[0].1, Record::Warm(saved) if saved == &first));
        assert_eq!(lock(&owner.state).log_end, Some(end));
    }
    #[test]
    fn an_idle_watched_owner_builds_and_answers_nothing_over_timer_ticks() {
        let tmp = tempdir();
        let (owner, clock) = warming_owner(tmp.path());
        views(&owner, &["view", "other"]);
        tick(&owner);
        let view = || owner.view("view", 0, 0, false, &|_| Vec::new()).unwrap();
        let (version, _) = view();
        let builds = owner.builds();
        let watched = owner.clone();
        let (waiting, ready) = std::sync::mpsc::sync_channel(1);
        let watch = thread::spawn(move || {
            let entered = std::cell::Cell::new(false);
            watched.signal.wait(version, HANG, &|| {
                if !entered.replace(true) {
                    waiting.send(()).unwrap();
                }
                false
            })
        });
        ready
            .recv_timeout(HANG)
            .expect("the watch entered its wait");
        let started = Instant::now();
        // An idle owner has no timer due, and its ticks change nothing: a
        // thousand status calls share one build and answer no watch.
        for _ in 0..1000 {
            assert_eq!(owner.next_tick(), None);
            tick(&owner);
            assert_eq!(owner.signal.version(), version, "inspection is read-only");
            assert_eq!(owner.builds(), builds, "inspection builds no status");
            clock.advance(Duration::from_secs(1));
            let (now, status) = view();
            assert_eq!(now, version);
            assert!(status.busy.is_none());
            assert_eq!(owner.builds(), builds, "unchanged status stays cached");
            assert!(!watch.is_finished(), "an idle tick answers no watch");
        }
        assert!(started.elapsed() < HANG, "status calls waited");
        assert_eq!(owner.builds(), builds, "an unchanged status is built once");
        assert!(!watch.is_finished(), "no change, no watch reply");
        owner.detach("other");
        assert!(
            watch.join().unwrap() > version,
            "a change answers the watch"
        );
        view();
        assert_eq!(owner.builds(), builds + 1);
    }
    #[test]
    fn an_idle_settle_answers_the_log_range_it_wrote() {
        let tmp = tempdir();
        let (owner, base) = idle_settings_owner(tmp.path());
        let before = log_len(&owner.path);
        let written = owner
            .settle(None, Some(&base), &renamed(&base, "renamed"), None)
            .unwrap();
        assert_eq!(written, Some((before, log_len(&owner.path))));
        assert!(before < log_len(&owner.path));
    }
    fn idle_settings_owner(path: &Path) -> (Arc<Session>, Settings) {
        let (owner, _) = warming_owner(path);
        let base = settings(None, "fixture".into());
        let mut log = session::Session::existing(&owner.path).unwrap();
        log.load(&lh_host::cancel::Flag::new(false)).unwrap();
        log.append(Record::Settings(base.clone())).unwrap();
        log.journal
            .fence(lh_host::session::journal::Fence::Saved)
            .unwrap();
        drop(log);
        (owner, base)
    }
    fn defer(owner: &Session, base: &Settings, now: &Settings) {
        lock(&owner.state).busy = Some(7);
        assert_eq!(owner.settle(Some(7), Some(base), now, None).unwrap(), None);
        lock(&owner.state).busy = None;
    }
    fn applies(owner: &Session, now: &Settings) {
        let (applied, range) = owner.apply_settings().unwrap();
        assert!(applied && range.is_some());
        assert!(lock(&owner.machine).pending.empty());
        assert!(!lock(&owner.state).settings_pending);
        let facts = facts(owner);
        assert_eq!(facts.settings.as_ref(), Some(now));
        assert_eq!(facts.durable, facts.end);
    }
    #[test]
    fn rejected_settings_dispatch_drops_failed_intent_and_cannot_apply_it_later() {
        for disconnected in [false, true] {
            let tmp = tempdir();
            let (owner, base) = idle_settings_owner(tmp.path());
            let end = log_len(&owner.path);
            let receive = owner.unserviced_resident();
            let _receive = (!disconnected).then_some(receive);
            let version = owner.signal.version();
            let rename = renamed(&base, "rejected rename");
            let error = owner.settle(None, Some(&base), &rename, None).unwrap_err();
            assert_eq!(error.name(), "RuntimeCommandLimit");
            assert!(lock(&owner.machine).pending.empty());
            assert!(!lock(&owner.state).settings_pending);
            assert!(
                !lock(&owner.state).log_failed,
                "no journal write was attempted"
            );
            assert!(
                !owner.retained(),
                "a rejected save must not retain the runtime"
            );
            assert!(owner.signal.version() > version);
            let refused = ["RuntimeCommandLimit"];
            assert_eq!(diagnostic_names(&owner), refused);
            assert_eq!(log_len(&owner.path), end);
            // Remove only this unserviced fixture, then use real maintenance
            // and the resident completion barrier. It must not retry the patch.
            lock(&owner.resident).take();
            owner.maintain();
            assert!(!owner.resident_facts().writer);
            assert_eq!(log_len(&owner.path), end);
            let facts = facts(&owner);
            assert_eq!(facts.settings.as_ref(), Some(&base));
            assert_eq!((facts.end, facts.durable), (end, end));
            assert_eq!(diagnostic_names(&owner), refused);
        }
    }
    #[test]
    fn rejected_settings_outcome_preserves_a_newer_pending_revision() {
        let tmp = tempdir();
        let (owner, base) = idle_settings_owner(tmp.path());
        let second = renamed(&base, "newer rename");
        // Reuse the active/deferred merge boundary, then deliver the older
        // dispatch outcome only after the newer revision has been accepted.
        defer(&owner, &base, &renamed(&base, "rejected older rename"));
        let revision = lock(&owner.machine).revision;
        defer(&owner, &base, &second);
        let version = owner.signal.version();
        owner.settings_finished(revision, &Err(Error::new("RuntimeCommandLimit")));
        assert!(lock(&owner.machine).revision > revision);
        assert_eq!(lock(&owner.machine).pending.name, Some(second.name.clone()));
        assert!(lock(&owner.state).settings_pending);
        assert!(owner.retained());
        assert!(owner.signal.version() > version);
        let refused = ["RuntimeCommandLimit"];
        assert_eq!(diagnostic_names(&owner), refused);
        applies(&owner, &second);
        assert_eq!(diagnostic_names(&owner), refused);
    }

    #[test]
    fn failed_settings_snapshot_preserves_a_newer_pending_revision() {
        let tmp = tempdir();
        let (owner, base) = idle_settings_owner(tmp.path());
        let first = renamed(&base, "older save");
        let second = renamed(&base, "newer save");
        let (began, release) = session::fault::stall_failure(&owner.path, "saved");
        thread::scope(|scope| {
            let release = release;
            let saving = scope.spawn(|| owner.settle(None, Some(&base), &first, None));
            began.recv_timeout(HANG).unwrap();
            let captured = lock(&owner.machine).revision;
            // Reuse the deterministic busy/deferred boundary used by the
            // merge tests: settle the newer patch without waiting on the writer.
            defer(&owner, &base, &second);
            assert!(lock(&owner.machine).revision > captured);
            release.send(()).unwrap();
            assert!(saving.join().unwrap().is_err());
        });
        assert!(lock(&owner.state).settings_pending);
        assert_eq!(lock(&owner.machine).pending.name, Some(second.name.clone()));
        applies(&owner, &second);
        assert_eq!(diagnostic_names(&owner), ["IoError"]);
    }
    #[test]
    fn each_view_reads_how_its_own_run_ended() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let session = owner_at(tmp.path());
        views(&session, &["first", "second"]);
        let mine = submit(&session, "first", 1, "first run", Some(0), None, &launch).unwrap();
        finished(&session, "first");
        let seen = lock(&session.state).log_end;
        let theirs = submit(&session, "second", 2, "second run", seen, None, &launch).unwrap();
        finished(&session, "second");
        let first = st(&session, "first");
        assert_eq!(first.failure.unwrap().run, theirs.run);
        let hidden = "another view's later run never hides this view's end";
        assert_eq!(first.ended.unwrap().run, mine.run, "{hidden}");
        assert_eq!(st(&session, "second").ended.unwrap().run, theirs.run);
        assert_eq!(peer.finish().len(), 2);
    }
    #[test]
    fn a_stalled_append_blocks_neither_status_nor_maintenance() {
        let tmp = tempdir();
        let (owner, clock) = warming_owner(tmp.path());
        views(&owner, &["view"]);
        let (began, release) = session::fault::stall(&owner.path, "warm");
        owner.warming.pend(vec![warm(&clock, 1)]);
        let stalled = owner.clone();
        let appending = thread::spawn(move || stalled.maintain());
        began
            .recv_timeout(HANG)
            .expect("the append reached its sync");
        let started = Instant::now();
        for _ in 0..100 {
            assert!(st(&owner, "view").busy.is_none());
            owner.maintain();
        }
        assert!(started.elapsed() < HANG, "status waited on the append");
        drop(release);
        appending.join().unwrap();
        owner.resident_facts();
        assert_eq!(lock(&owner.state).log_end, Some(log_len(&owner.path)));
        assert_eq!(folded(&owner.path).warm_requests, 1, "appended once");
    }
    #[test]
    fn native_post_unwind_abandons_full_queue_and_headers_releases_writer_and_resolves_routes() {
        use std::{
            io::{Read, Write},
            sync::mpsc::sync_channel,
        };
        for full in [true, false] {
            let tmp = tempdir();
            let (requested, request) = sync_channel(1);
            let (disconnected, disconnect) = sync_channel(1);
            let peer = Peer::serve(2, move |n, stream| {
                if n == 1 {
                    stream.write_all(&response(&chat(None))).unwrap();
                    return;
                }
                requested.send(()).unwrap();
                stream.set_read_timeout(Some(HANG)).unwrap();
                stream.set_write_timeout(Some(HANG)).unwrap();
                if full {
                    // More than the complete eight-fact queue plus a push.
                    // The consumer has not polled a single Head/Bytes fact.
                    let _ = stream.write_all(&response(&"x".repeat(256 * 1024)));
                }
                use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset};
                let closed = match stream.read(&mut [0]) {
                    Ok(0) => true,
                    Err(error) => matches!(
                        error.kind(),
                        ConnectionReset | BrokenPipe | ConnectionAborted
                    ),
                    _ => false,
                };
                disconnected.send(closed).unwrap();
            });
            let cfg = config_at(tmp.path(), &peer.url);
            let launch = Launch::capture(&cfg).unwrap();
            let path = tmp.path().join("session");
            // A real unprocessed orphan supplies an offered Acked transaction
            // while the unrelated failing run owns the resident thread.
            started_log(&path, &cfg)
                .append(accepted(1, "orphan to acknowledge"))
                .unwrap();
            let owner = opened(path.clone(), tmp.path());
            views(&owner, &["view"]);
            let orphan = offered(&owner, "view")[0].clone();
            let (reached, consumer) = sync_channel(1);
            let (unwind, panic_now) = sync_channel(1);
            *lock(&owner.post_unwind) = Some(PostUnwind {
                full,
                reached,
                unwind: panic_now,
            });
            let initial = submit(&owner, "view", 1, "failing run", None, None, &launch).unwrap();
            request.recv_timeout(HANG).unwrap();
            consumer
                .recv_timeout(HANG)
                .expect("native consumer reached its proven boundary");
            let submitting = owner.clone();
            let lost = "must not be accepted or replayed";
            let (admission, pending) = sent(move || {
                let admit = prompt_admit(lost, None, Some(initial.run));
                submitting.admit_key("view", key("0000000000000003", 1), admit, &launch)
            });
            let acknowledging = owner.clone();
            let (ack, acknowledging_thread) =
                sent(move || acknowledging.acknowledge("view", orphan.sequence));
            // Wait on the actual enqueue signal, not guessed scheduler sleeps.
            let end = Instant::now() + HANG;
            loop {
                let version = owner.signal.version();
                let state = lock(&owner.state);
                if !state.admissions.queued.is_empty() && !state.acknowledgements.queued.is_empty()
                {
                    break;
                }
                drop(state);
                assert!(
                    Instant::now() < end,
                    "callers did not reach their native queues"
                );
                owner.signal.wait(
                    version,
                    end.saturating_duration_since(Instant::now()),
                    &|| false,
                );
            }
            unanswered(&admission);
            unanswered(&ack);
            assert_eq!(st(&owner, "view").busy, Some(initial.run));
            unwind.send(()).unwrap();
            assert_eq!(
                refused_by(&admission),
                "RuntimeEngineFailed",
                "unwind resolves admission"
            );
            // The unwind dropped the journal. Its reload is a new recovery epoch: the
            // offered acknowledgment is obsolete, never applied to what may be another
            // log, and the input is offered again.
            assert_eq!(refused_by(&ack), "RecoveryObsolete");
            lh_testkit::joined(pending);
            lh_testkit::joined(acknowledging_thread);
            // Inspect is serviced only after Run's scope has joined and the
            // queued ack has completed. A retained effect would prevent it.
            owner.resident_facts();
            assert!(
                disconnect
                    .recv_timeout(HANG)
                    .expect("provider connection released")
            );
            let failed = st(&owner, "view");
            assert!(failed.busy.is_none());
            let ended = failed.ended.unwrap();
            assert_eq!(ended.error.as_deref(), Some("RuntimeEngineFailed"));
            assert!(!ended.recorded && ended.done.is_none() && ended.diagnostic.is_none());
            let again = st(&owner, "view").ended.unwrap().run;
            assert_eq!(again, ended.run, "one stable end, not another completion");
            {
                let state = lock(&owner.state);
                assert!(state.admissions.routes.is_empty() && state.admissions.queued.is_empty());
                let acks = &state.acknowledgements;
                assert!(acks.routes.is_empty() && acks.queued.is_empty());
            }
            let once = poll(&owner, "view", 0, 0).unwrap();
            assert_eq!(once.finished.len(), 1);
            assert_eq!(
                once.finished[0].error.as_deref(),
                Some("RuntimeEngineFailed")
            );
            assert!(
                poll(&owner, "view", ended.run, 0)
                    .unwrap()
                    .finished
                    .is_empty()
            );
            let offers = offered(&owner, "view");
            assert_eq!(offers.len(), 1);
            assert_eq!(offers[0].receipt, orphan.receipt);
            owner.acknowledge("view", offers[0].sequence).unwrap();
            let busy = refusal(session::Session::existing(&path));
            assert_eq!(
                busy, "SessionBusy",
                "the resumed acknowledgment owns the lifetime journal"
            );
            let records = entries(&path);
            assert_eq!(count(&records, "started"), 1);
            assert_eq!(count(&records, "done"), 0);
            assert_eq!(count(&records, "acked"), 1);
            assert!(!records.iter().any(|r| r["text"] == lost));
            let before_recovery = fs::read(path.join(LOG)).unwrap();
            owner.detach("view");
            drop(owner);
            let reopened = opened(path.clone(), tmp.path());
            views(&reopened, &["replacement"]);
            assert!(offered(&reopened, "replacement").is_empty());
            let after = fs::read(path.join(LOG)).unwrap();
            assert_eq!(after, before_recovery, "reopen never replays work");
            let launch = Launch::capture(&cfg).unwrap();
            let work = "new deliberate work";
            let next = submit(&reopened, "replacement", 1, work, None, None, &launch).unwrap();
            let done = finished(&reopened, "replacement");
            assert_eq!(done.finished.len(), 1);
            assert_eq!(done.finished[0].run, next.run);
            assert_eq!(done.finished[0].outcome, Some(Outcome::Completed));
            assert_eq!(
                peer.finish().len(),
                2,
                "only failed request and new explicit work"
            );
            let records = entries(&path);
            assert_eq!(count(&records, "started"), 2);
            assert_eq!(count(&records, "done"), 1);
        }
    }

    /// Real process waits, not stubbed completions. The second Accepted is
    /// synced before release; no FIFO release or tool/key deadline ends a wait.
    #[test]
    fn native_unwind_cancels_held_shell_policy_renewal_and_first_key_after_durable_admission() {
        for seam in ["shell", "policy", "renewal", "first-key"] {
            let tmp = tempdir();
            let started = tmp.path().join("started");
            let release = tmp.path().join("never-released");
            fifo(&started);
            fifo(&release);
            let (started_at, released_at) = (started.display(), release.display());
            let held =
                format!("printf ready > '{started_at}'; IFS= read -r answer < '{released_at}'");
            let first_reply = if seam == "renewal" {
                b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec()
            } else {
                let command = if seam == "shell" {
                    &held
                } else {
                    "printf should-not-run"
                };
                response(&chat(Some(json!([lh_testkit::call(0, "held", command)]))))
            };
            let peer = Peer::start(if seam == "first-key" {
                Vec::new()
            } else {
                vec![first_reply]
            });
            let cfg = config_at(tmp.path(), &peer.url);
            let cfg = edited(&cfg, |value| {
                value["policy"] = match seam {
                    "policy" => json!({"shell":["/bin/sh", "-c", held]}),
                    _ => json!({"shell":"allow"}),
                };
                let profile = &mut value["profiles"][&cfg.name];
                if seam == "renewal" {
                    let once = tmp.path().join("key-once");
                    let once = once.display();
                    profile["api_key_command"] = json!(format!(
                        "if [ -f '{once}' ]; then {held}; else : > '{once}'; printf synthetic; fi"
                    ));
                } else if seam == "first-key" {
                    profile["api_key_command"] = json!(held);
                }
            });
            let launch = Launch::capture(&cfg).unwrap();
            let owner = owner_at(tmp.path());
            views(&owner, &["initial", "other"]);
            let (waiting, reader) = sent(move || fs::read(started).unwrap());
            let (initial, submit) = admit_initial(&owner, "initial work", &launch);
            assert_eq!(waiting.recv_timeout(HANG).unwrap(), b"ready", "{seam}");
            if seam == "first-key" {
                assert!(!owner.path.exists());
            }
            let run = owner.busy().unwrap();
            let (syncing, release_sync) = session::fault::stall(&owner.path, "accepted");
            let other = owner.clone();
            let kept = "durable while effect held";
            let (receipt, second_caller) = sent(move || {
                let admit = prompt_admit(kept, None, Some(run));
                other.admit_key("other", key("0000000000000002", 1), admit, &launch)
            });
            syncing
                .recv_timeout(HANG)
                .expect("busy admission reached its real sync");
            unanswered(&receipt);
            let during_sync = st(&owner, "other");
            assert!(
                during_sync.queued.is_empty(),
                "no publication before sync: {seam}"
            );
            assert_eq!(during_sync.busy, Some(run));
            release_sync.send(()).unwrap();
            let second = receipt
                .recv_timeout(HANG)
                .expect("receipt before held effect release");
            let second = second.unwrap().prompt_receipt().unwrap().clone();
            lh_testkit::joined(second_caller);
            let message =
                |r: &serde_json::Value| r["type"] == "message" && r["message"]["content"] == kept;
            let before = entries(&owner.path);
            assert!(before.iter().any(|r| r["type"] == "accepted"
                && r["client"] == "0000000000000002"
                && r["input"] == second.input));
            assert!(!before.iter().any(message));
            // Confirm a live supervisor before injecting at the native engine
            // polling boundary; merely dropping Pending must not await its deadline.
            *lock(&owner.effect_unwind) = Some(Box::new(|| panic!("native task consumer unwind")));
            owner.signal.bump();
            let facts = owner.resident_facts();
            assert!(
                !facts.writer,
                "unwind drops the faulted run's journal: {seam}"
            );
            let reply = initial.recv_timeout(HANG).unwrap().unwrap();
            if seam == "first-key" {
                let AdmitReply::Refused(failure) = reply else {
                    panic!("draft accepted before key");
                };
                assert_eq!(failure.error.as_deref(), Some("RuntimeEngineFailed"));
            } else {
                assert!(matches!(reply, AdmitReply::Admitted(_)));
            }
            lh_testkit::joined(submit);
            lh_testkit::joined(reader);
            let end = st(&owner, "other");
            assert!(end.busy.is_none(), "{seam}");
            assert_eq!(
                end.failure.unwrap().error.as_deref(),
                Some("RuntimeEngineFailed")
            );
            assert!(end.returned.iter().any(|r| r.receipt == second));
            drop(
                session::Session::existing(&owner.path)
                    .expect("journal available after task unwind"),
            );
            let after = entries(&owner.path);
            assert_eq!(count(&after, "done"), 0);
            assert!(!after.iter().any(message));
            assert_eq!(peer.finish().len(), usize::from(seam != "first-key"));
        }
    }

    #[test]
    fn a_worker_panic_in_one_session_leaves_the_other_running_and_reports_uncertainty() {
        let tmp = tempdir();
        let panicking = Peer::start(vec![never_executed("unwind")]);
        let running = Peer::start(vec![response(&chat(None))]);
        let session = |name: &str| opened(tmp.path().join(name), tmp.path());
        let (failing, other) = (session("failing"), session("other"));
        views(&failing, &["view"]);
        views(&other, &["view"]);
        let run = panicking_run(&failing);
        let cfg = config_at(tmp.path(), &panicking.url);
        let worker = failing.clone();
        let unwinding = thread::spawn(move || run_worker(&worker, cfg, "unwind", run));
        let other_config = tmp.path().join("other-config");
        fs::create_dir(&other_config).unwrap();
        let launch = Launch::capture(&config_at(&other_config, &running.url)).unwrap();
        submit(&other, "view", 1, "go on", Some(0), None, &launch).unwrap();
        unwinding.join().unwrap();
        // Before a poll: its recovery opens the journal again.
        assert!(!failing.resident_writer(), "the next run reopens");
        let ended = finished(&other, "view");
        assert_eq!(ended.finished.len(), 1);
        assert!(
            ended.finished[0].recorded,
            "the other session ran to its Done"
        );
        let failed = poll(&failing, "view", 0, 0).unwrap();
        assert_eq!(failed.finished.len(), 1);
        assert_eq!(
            failed.finished[0].error.as_deref(),
            Some("RuntimeEngineFailed")
        );
        assert!(
            !failed.finished[0].recorded,
            "what the panic left is uncertain"
        );
        assert!(failed.busy.is_none());
        assert!(other.resident_writer());
        assert_eq!(panicking.finish().len(), 1);
        assert_eq!(running.finish().len(), 1);
    }
    fn panicking_run(owner: &Session) -> Run {
        {
            // As admission does: the launch input is not a follow-up.
            let mut state = lock(&owner.state);
            state.busy = Some(9);
            state.launch = Some(lh_host::client::admission_key().unwrap());
        }
        let run = owner.target(9, Some(0));
        lock(&owner.state).panic_on_ask = true;
        run
    }
    fn run_worker(owner: &Arc<Session>, cfg: Config, text: &str, run: Run) {
        let host = &mut NativeHost::default();
        owner
            .clone()
            .work(cfg, Task::Prompt(text.into()), None, run, true, None, host);
    }
    fn fixture_dispatch() -> lh_core::record::Dispatch {
        lh_core::record::Dispatch {
            turn: 1,
            tool_call_id: "call".into(),
            parent_bytes: 1,
        }
    }
    fn finished(session: &Session, client: &str) -> Update {
        spin("turn did not finish", || {
            poll(session, client, 0, 0)
                .unwrap()
                .busy
                .is_none()
                .then_some(())
        });
        // Idle publication precedes the worker releasing machine.
        // Drive maintenance only after that critical section ends.
        drop(lock(&session.machine));
        poll(session, client, 0, 0).unwrap()
    }
    fn prompt(id: u64, text: &str) -> Prompt {
        let client = format!("client-{id}");
        let receipt = Receipt {
            input: id,
            client: client.clone(),
            id,
        };
        let text = text.into();
        Prompt {
            recipient: Some(client),
            receipt,
            text,
            parent: false,
            fenced: false,
        }
    }
    fn agent(index: usize, id: &str, arguments: serde_json::Value) -> serde_json::Value {
        json!({"index":index,"id":id,"type":"function","function":{"name":"agent","arguments":arguments.to_string()}})
    }
    fn delegate(name: &str, profile: &str) -> Vec<u8> {
        let send = json!({"name":name,"profile":profile,"prompt":"delegated prompt"});
        let calls = json!([
            agent(0, "send", send),
            agent(1, "wait", json!({"wait":[name]}))
        ]);
        response(&chat(Some(calls)))
    }
    fn tree_config(path: &std::path::Path, root: &str, child: &str, grand: &str) -> Config {
        let config = path.join("config.json");
        lh_host::file::create_dir(&path.join("sessions")).unwrap();
        lh_testkit::write(
            &config,
            json!({
                "default":"root", "proxy_env":false,
                "policy":{"agent":"allow"},
                "profiles":{
                    "root":{"endpoint":root,"model":"root","agents":["child"]},
                    "child":{"endpoint":child,"model":"child","agents":["grand"]},
                    "grand":{"endpoint":grand,"model":"grand"}
                }
            }),
        );
        let mut cfg = crate::test_support::loaded(&config, None);
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        cfg
    }
    fn question(registry: &Registry, session: &Session, view: &str) -> Question {
        spin("linked question was not published", || {
            registry.maintain();
            tree_poll(registry, session, view)
                .questions
                .into_iter()
                .next()
        })
    }
    fn tree_finished(registry: &Registry, session: &Session, view: &str) -> Update {
        spin(
            "tree did not reach idle (possible maintenance/parent wait deadlock)",
            || {
                registry.maintain();
                Some(tree_poll(registry, session, view)).filter(|update| update.busy.is_none())
            },
        )
    }
    fn profile(cfg: &Config, profile: &str) -> Launch {
        let mut cfg = crate::test_support::loaded(&cfg.path, Some(profile));
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        Launch::capture(&cfg).unwrap()
    }
    fn tree_root(tmp: &Path, cfg: &Config, text: &str) -> (Arc<Registry>, Arc<Session>, Admission) {
        let registry = registry(tmp);
        let root = registry.session(&tmp.join("sessions/root")).unwrap();
        views(&root, &["root-view"]);
        let launch = Launch::capture(cfg).unwrap();
        let accepted = submit(&root, "root-view", 1, text, Some(0), None, &launch).unwrap();
        (registry, root, accepted)
    }
    #[test]
    fn send_now_restarts_all_input_fifo_with_fresh_control_and_live_parent_work() {
        for outcome in [None, Some(Outcome::Completed)] {
            let tmp = tempdir();
            let session = owner_at(tmp.path());
            let mut run = queued_run(&session, &["one", "two", "three"]);
            let (old, stale) = (run.id, run.handle.clone());
            let queued = receipts(lock(&session.state).waiting());
            let (work, _, ended) = counted_work(&session);
            let servers = lock(&session.machine).servers.as_ref().unwrap().clone();
            assert!(session.send_now(old));
            assert!(!session.send_now(old), "intent cannot be accepted twice");
            assert!(stale.stopped());
            assert_eq!(project_claim(&session), None);
            let error = outcome.is_none().then_some("Cancelled");
            let next = finish_run(&session, &mut run, true, outcome, error);
            assert_eq!(next.as_deref(), Some("one"));
            assert_ne!(run.id, old);
            assert!(
                work.0.child_running(work.1),
                "interruption must not finish the parent's work"
            );
            assert_eq!(ended.load(Ordering::Relaxed), 0);
            assert!(!session.send_now(old));
            assert!(session.stop(old) != Stop::Stopped);
            stale.stop();
            assert!(
                !run.handle.stopped(),
                "old controls cannot cancel the successor"
            );
            {
                let machine = lock(&session.machine);
                assert!(Arc::ptr_eq(machine.servers.as_ref().unwrap(), &servers));
                assert_eq!(project_claim(&session).as_deref(), Some("two"));
                // take/reset is also exercised on the next finish after an
                // unfinished claim; admission metadata owns recovery.
                let state = lock(&session.state);
                assert_eq!(state.send_now, None);
                assert_eq!(receipts(&state.pending), queued);
            }
            assert_eq!(
                finish_run(&session, &mut run, true, None, Some("Cancelled")),
                None
            );
            assert_eq!(ended.load(Ordering::Relaxed), 1);
            assert!(!work.0.child_running(work.1));
            assert_eq!(
                texts(&lock(&session.state).returned),
                ["one", "two", "three"]
            );
        }
    }

    #[test]
    fn send_now_preserves_pending_initial_fifo_identity_and_parent_delivery_cutoff() {
        for (parent, outcome) in [false, true]
            .into_iter()
            .flat_map(|parent| [None, Some(Outcome::Completed)].map(|outcome| (parent, outcome)))
        {
            let tmp = tempdir();
            let session = owner_at(tmp.path());
            let mut run = queued_run(&session, &["original initial", "queued two"]);
            let _idle_on_panic = SyntheticIdleOnPanic(&session);
            let initial = initial(run.id, "original initial", parent);
            let receipt = initial.receipt.clone();
            let queued = receipts(lock(&session.state).waiting());
            let (work, link, ended) = counted_work(&session);
            {
                let mut state = lock(&session.state);
                state.set_initial(Some(initial));
                state.link = Some(link);
                state.pinned = true;
            }
            assert!(
                session.send_now(run.id),
                "an ordinary pending initial is eligible"
            );
            let previous = run.id;
            let error = outcome.is_none().then_some("Cancelled");
            let next = finish_run(&session, &mut run, true, outcome, error);
            assert_eq!(next.as_deref(), Some("original initial"));
            assert_ne!(run.id, previous);
            assert!(work.0.child_running(work.1));
            assert_eq!(work.0.child_parent_end(work.1), None);
            assert_eq!(ended.load(Ordering::Relaxed), 0);
            {
                let state = lock(&session.state);
                let initial = state.initial().unwrap();
                assert_eq!(initial.receipt, receipt);
                assert_eq!(initial.parent, parent);
                assert_eq!(receipts(state.waiting()), queued);
                assert_eq!(state.restarted, Some(run.id));
            }
            assert!(
                !session.send_now(run.id),
                "double Enter must not cancel undelivered initial"
            );
            assert!(!run.handle.stopped());
            fs::create_dir(&session.path).unwrap();
            let delivered = ["original initial", "original initial", "queued two"];
            for (index, text) in delivered.into_iter().enumerate() {
                if index != 0 {
                    assert_eq!(project_claim(&session).as_deref(), Some(text));
                }
                fs::write(session.path.join(LOG), vec![b'x'; 13 * (index + 1)]).unwrap();
                let mut state = lock(&session.state);
                let next = state.initial().or_else(|| state.waiting().next());
                let id = next.expect("next admitted identity").id();
                deliver(&mut state, Some(&id), user(text), log_len(&session.path));
                drop(state);
                assert_eq!(
                    work.0.child_parent_end(work.1),
                    parent.then_some(13),
                    "only the preserved parent's first delivery publishes its exact cutoff"
                );
            }
            let next = finish_run(&session, &mut run, true, Some(Outcome::Completed), None);
            assert_eq!(next, None);
            assert_eq!(
                work.0.child_outcome(work.1).unwrap().unwrap(),
                Outcome::Completed
            );
            assert_eq!(ended.load(Ordering::Relaxed), 1);
            let state = lock(&session.state);
            assert!(state.initial().is_none() && state.waiting().next().is_none());
            assert!(state.returned.is_empty());
            assert_eq!(state.restarted, None);
        }
    }

    #[test]
    fn failed_forced_followup_setup_returns_only_view_input_not_parent_initial() {
        for parent in [false, true] {
            let tmp = tempdir();
            let session = viewed(tmp.path());
            let mut run = queued_run(&session, &["queued one", "queued two"]);
            let _idle_on_panic = SyntheticIdleOnPanic(&session);
            lock(&session.state).set_initial(Some(initial(run.id, "original initial", parent)));
            assert!(session.send_now(run.id));
            session.run_limit.store(true, Ordering::Relaxed);
            let next = finish_run(&session, &mut run, true, None, Some("Cancelled"));
            bounded(&session, &mut run, &next);
            assert_eq!(next, None);
            let update = poll(&session, "view", 0, 0).unwrap();
            let returned: Vec<_> = update.returned.iter().map(|p| p.text.as_str()).collect();
            let queued = ["queued one", "queued two"];
            if parent {
                assert_eq!(returned, queued);
            } else {
                assert_eq!(returned, [&["original initial"][..], &queued].concat());
            }
            assert!(update.returned.iter().all(|p| p.receipt.client != "parent"));
            assert_eq!(update.busy, None);
            assert_eq!(lock(&session.state).restarted, None);
        }
    }
    /// Keeps a regression bounded even if it accidentally starts a synthetic
    /// follow-up `next`, which has no worker to finish it.
    fn bounded(session: &Session, run: &mut Run, next: &Option<String>) {
        if next.is_some() {
            session.stop(run.id);
            cancel_run(session, run);
        }
    }

    #[test]
    fn ordinary_completed_followup_never_retries_parent_initial_or_defers_compaction() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        let mut run = queued_run(&session, &["queued input"]);
        let _idle_on_panic = SyntheticIdleOnPanic(&session);
        {
            let mut state = lock(&session.state);
            state.set_initial(Some(initial(run.id, "undelivered parent initial", true)));
            state.restarted = Some(run.id);
        }
        let next = finish_run(&session, &mut run, true, Some(Outcome::Completed), None);
        assert_eq!(next.as_deref(), Some("queued input"));
        assert_eq!(lock(&session.state).restarted, None);
        assert!(!lock(&session.state).initial().unwrap().parent);
        cancel_run(&session, &mut run);
        assert_eq!(texts(&lock(&session.state).returned), ["queued input"]);
    }

    #[test]
    fn send_now_refuses_empty_restarted_initial_stale_and_already_delivering_runs() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        let mut run = queued_run(&session, &[]);
        assert!(!session.send_now(run.id));
        {
            let _machine = lock(&session.machine);
            lock(&session.state).pending.push_back(prompt(1, "waiting"));
        }
        assert!(!session.send_now(run.id + 1));
        for parent in [false, true] {
            let mut initial = prompt(2, "initial still undelivered");
            initial.parent = parent;
            {
                let mut state = lock(&session.state);
                state.set_initial(Some(initial));
                state.restarted = Some(run.id);
            }
            assert!(!session.send_now(run.id));
            let mut state = lock(&session.state);
            state.set_initial(None);
            state.restarted = None;
        }
        assert_eq!(project_claim(&session).as_deref(), Some("waiting"));
        assert!(!session.send_now(run.id));
        assert!(
            !run.handle.stopped(),
            "already delivering is a harmless no-op"
        );
        assert_eq!(lock(&session.state).send_now, None);
        cancel_run(&session, &mut run);
        assert!(!session.send_now(run.id), "idle is not a force-send target");
        assert!(lock(&session.state).inserting.is_none());
    }

    #[test]
    fn send_now_refuses_stopped_shutdown_cancelled_parent_or_existing_intent() {
        for reason in [
            "stopped",
            "shutdown",
            "parent-link",
            "parent-work",
            "intent",
            "no-handle",
        ] {
            let tmp = tempdir();
            let session = owner_at(tmp.path());
            let mut run = queued_run(&session, &["waiting"]);
            let (work, parent) = linked_work(&session);
            match reason {
                "stopped" => run.handle.stop(),
                "shutdown" => session.interrupt(),
                "parent-link" => parent.store(true, Ordering::Release),
                "parent-work" => work.0.stop_child_interval(work.1),
                "intent" => lock(&session.state).send_now = Some(run.id),
                "no-handle" => lock(&session.state).handle = None,
                _ => unreachable!(),
            }
            assert!(!session.send_now(run.id), "{reason}");
            let state = lock(&session.state);
            let waiting: Vec<_> = state.waiting().map(|p| p.text.as_ref()).collect();
            assert_eq!(
                waiting,
                ["waiting"],
                "a refusal must not close the queue: {reason}"
            );
            drop(state);
            assert_eq!(
                run.handle.stopped(),
                matches!(reason, "stopped" | "shutdown")
            );
            cancel_run(&session, &mut run);
        }
    }
    fn linked_work(session: &Arc<Session>) -> ((Arc<Session>, u64), Arc<lh_host::cancel::Flag>) {
        let work = session.fixture_child();
        let parent = flag();
        pin(session, work.1, &link("child", parent.clone()), || {});
        (work, parent)
    }

    #[test]
    fn registry_send_now_is_session_local_and_cancels_only_captured_descendant_work() {
        let tmp = tempdir();
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let open = |name: &str| registry.session(&tmp.path().join(name)).unwrap();
        let [root, child, grand, other] = ["root", "child", "grand", "other"].map(open);
        let mut root_run = queued_run(&root, &["root waiting"]);
        let mut child_run = queued_run(&child, &["child waiting"]);
        let mut grand_run = queued_run(&grand, &["grand waiting"]);
        let mut other_run = queued_run(&other, &["independent waiting"]);
        let mut works = Vec::new();
        for (owner, parent, run) in [(&child, &root, root_run.id), (&grand, &child, child_run.id)] {
            let work = owner.fixture_child();
            let mut link = link("linked", flag());
            link.parent = Some(Parent {
                path: parent.path.clone(),
                run,
            });
            pin(owner, work.1, &link, || {});
            lock(&owner.state).link = Some(link);
            works.push(work);
        }
        assert!(
            !registry.send_now(&root, child_run.id),
            "must not use child target routing"
        );
        assert!(!child_run.handle.stopped());
        assert!(works.iter().all(|work| !work.0.child_stopped(work.1)));
        assert!(registry.send_now(&root, root_run.id));
        assert!(works.iter().all(|work| work.0.child_stopped(work.1)));
        registry.maintain();
        assert!(child_run.handle.stopped());
        assert!(grand_run.handle.stopped());
        assert!(!other_run.handle.stopped());
        for (owner, run) in [
            (&root, &mut root_run),
            (&child, &mut child_run),
            (&grand, &mut grand_run),
            (&other, &mut other_run),
        ] {
            cancel_run(owner, run);
        }
    }

    #[test]
    fn send_now_never_restarts_after_stop_shutdown_parent_cancel_failure_or_panic() {
        for reason in [
            "stop",
            "stop-completed",
            "shutdown",
            "shutdown-completed",
            "parent-link",
            "parent-work",
            "failure",
            "panic",
            "unrecorded",
            "approval",
        ] {
            let tmp = tempdir();
            let session = owner_at(tmp.path());
            let mut run = queued_run(&session, &["one", "two"]);
            let (work, parent) = linked_work(&session);
            assert!(session.send_now(run.id), "{reason}");
            let (mut recorded, mut outcome, mut error) = (true, None, Some("Cancelled"));
            match reason {
                "stop" | "stop-completed" => {
                    let stopped = session.stop(run.id) == Stop::Stopped;
                    assert!(stopped, "Ctrl-C overrides an already stopped handle");
                    assert_eq!(lock(&session.state).send_now, None);
                    let again = session.stop(run.id);
                    assert_eq!(
                        again,
                        Stop::AlreadyStopping,
                        "repeated ordinary stop remains a no-op"
                    );
                }
                "shutdown" | "shutdown-completed" => session.interrupt(),
                "parent-link" => parent.store(true, Ordering::Release),
                "parent-work" => work.0.stop_child_interval(work.1),
                "failure" => error = Some("SyntheticFailure"),
                "panic" => (recorded, error) = (false, Some("RuntimeEngineFailed")),
                "unrecorded" => recorded = false,
                "approval" => (outcome, error) = (Some(Outcome::ApprovalRequired), None),
                _ => unreachable!(),
            }
            if reason.ends_with("-completed") {
                (outcome, error) = (Some(Outcome::Completed), None);
            }
            let next = finish_run(&session, &mut run, recorded, outcome, error);
            bounded(&session, &mut run, &next);
            assert_eq!(next, None, "{reason}");
            let state = lock(&session.state);
            assert_eq!(state.busy, None, "{reason}");
            assert_eq!(state.send_now, None, "{reason}");
            assert_eq!(texts(&state.returned), ["one", "two"], "{reason}");
            if reason == "failure" || reason == "panic" {
                assert_eq!(state.last.as_ref().unwrap().error.as_deref(), error);
            }
            assert!(state.inserting.is_none(), "{reason}");
        }
    }

    #[test]
    fn contended_admission_does_not_block_maintenance_retirement_or_published_poll() {
        let tmp = tempdir();
        let session = viewed(tmp.path());
        lock(&session.state)
            .warn("already published".into())
            .unwrap();
        let machine = lock(&session.machine);
        let owner = session.clone();
        let (received, join) = sent(move || {
            owner.maintain();
            assert!(!owner.retire());
            poll(&owner, "view", 0, 0).unwrap()
        });
        // Keep the admission guard held until all three calls return.
        assert_eq!(received.recv_timeout(HANG).unwrap().busy, None);
        // A warning is memory only: the view reads it from a `Status`, never
        // from a replay of events.
        let warnings = session.status("view", 0, 0, true).unwrap().warnings;
        assert!(
            warnings
                .iter()
                .any(|(_, content)| content == "already published")
        );
        drop(machine);
        join.join().unwrap();
    }
    #[test]
    fn opened_child_and_grandchild_share_actual_work_and_one_routed_approval() {
        let tmp = tempdir();
        let grand_peer = Peer::start(vec![never_executed("asked"), response(&chat(None))]);
        let child_peer = Peer::start(vec![delegate("g", "grand"), response(&chat(None))]);
        let root_peer = Peer::start(vec![delegate("c", "child"), response(&chat(None))]);
        let cfg = tree_config(tmp.path(), &root_peer.url, &child_peer.url, &grand_peer.url);
        let (registry, root, accepted) = tree_root(tmp.path(), &cfg, "start tree");
        let asked = question(&registry, &root, "root-view");
        assert_eq!(asked.child.as_deref(), Some("c/g"));
        assert_ne!(asked.run, accepted.run);
        let child = registry.session(&root.path.join("agents/c")).unwrap();
        let grand = registry.session(&child.path.join("agents/g")).unwrap();
        views(&child, &["child-view"]);
        views(&grand, &["grand-view"]);
        let direct = tree_poll(&registry, &grand, "grand-view");
        assert_eq!(direct.busy, Some(asked.run));
        assert_eq!(direct.questions.len(), 1);
        assert_eq!(direct.questions[0].id, asked.id);
        let own = "question is published in its own session, not the parent";
        assert!(direct.questions[0].child.is_none(), "{own}");
        let user = |r: &serde_json::Value| r["type"] == "message" && r["message"]["role"] == "user";
        assert!(entries(&grand.path).iter().any(user));
        let through_child = tree_poll(&registry, &child, "child-view");
        assert_eq!(through_child.questions[0].child.as_deref(), Some("g"));
        let typed = "typed\nfull multiline input";
        let launch = profile(&cfg, "grand");
        let queued = submit(
            &grand,
            "grand-view",
            3,
            typed,
            None,
            Some(asked.run),
            &launch,
        )
        .unwrap();
        assert!(queued.queued);
        assert_eq!(queued.run, asked.run);
        child.detach("child-view");
        grand.detach("grand-view");
        let questions = tree_poll(&registry, &root, "root-view").questions;
        assert_eq!(
            questions.len(),
            1,
            "view detach must not cancel or duplicate the ask"
        );
        assert!(!registry.answer(&root, asked.run + 1, asked.id, Approval::AllowOnce));
        assert!(registry.answer(&root, asked.run, asked.id, Approval::Deny));
        assert!(!registry.answer(&grand, asked.run, asked.id, Approval::AllowOnce));
        let ended = tree_finished(&registry, &root, "root-view");
        assert_eq!(
            ended.finished.last().unwrap().outcome,
            Some(Outcome::Completed)
        );
        assert!(!registry.answer(&root, asked.run, asked.id, Approval::AllowOnce));
        let requests = grand_peer.finish().len();
        assert_eq!(
            requests, 2,
            "opening descendants must not duplicate inference"
        );
        let records = entries(&grand.path);
        let denied = |r: &&serde_json::Value| r["type"] == "policy" && r["approval"] == "deny";
        assert_eq!(records.iter().filter(denied).count(), 1);
        assert_eq!(messages(&records, typed), 1);
        let requests = child_peer.finish();
        assert_eq!(requests.len(), 2);
        let body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
        let counted = body["messages"].as_array().unwrap().iter().any(|message| {
            message["role"] == "tool"
                && (message["content"].as_str())
                    .is_some_and(|text| text.contains("the user sent it 1 message"))
        });
        assert!(counted, "queued messages count even inside one child turn");
        assert_eq!(root_peer.finish().len(), 2);
    }
    #[test]
    fn scripted_tree_never_publishes_questions_and_independent_child_reactivation_is_interactive() {
        let tmp = tempdir();
        let grand_peer = Peer::start(vec![never_executed("grand-scripted")]);
        let child_peer = Peer::start(vec![
            delegate("g", "grand"),
            response(&chat(None)),
            never_executed("child-independent"),
            response(&chat(None)),
        ]);
        let root_peer = Peer::start(vec![
            delegate("c", "child"),
            never_executed("root-scripted"),
        ]);
        let cfg = tree_config(tmp.path(), &root_peer.url, &child_peer.url, &grand_peer.url);
        let registry = registry(tmp.path());
        let root = registry.session(&tmp.path().join("sessions/root")).unwrap();
        views(&root, &["script", "watcher"]);
        let child = registry.session(&root.path.join("agents/c")).unwrap();
        let grand = registry.session(&child.path.join("agents/g")).unwrap();
        views(&child, &["child-view"]);
        views(&grand, &["grand-view"]);
        let task = Task::Prompt("start noninteractive tree".into());
        let admit = order(task, Some(0), None, true);
        let admission = root
            .admit("script", 1, admit, &Launch::capture(&cfg).unwrap())
            .unwrap();
        let update = spin("scripted tree did not finish", || {
            registry.maintain();
            let update = tree_poll(&registry, &root, "watcher");
            assert!(
                update.questions.is_empty(),
                "a scripted descendant asked a view"
            );
            Some(update).filter(|update| update.busy.is_none())
        });
        assert_eq!(update.finished.last().unwrap().run, admission.run);
        for session in [&root, &child, &grand] {
            let records = entries(&session.path);
            let manual = |r: &serde_json::Value| r["type"] == "policy" && !r["approval"].is_null();
            let manual = records.iter().any(manual);
            assert!(
                !manual,
                "scripted descendants must never record a manual approval"
            );
            if !Arc::ptr_eq(session, &child) {
                let ask = |r: &serde_json::Value| r["type"] == "policy" && r["decision"] == "ask";
                assert!(
                    records.iter().any(ask),
                    "direct scripted asks must still be recorded"
                );
            }
            let state = lock(&session.state);
            assert!(state.questions.is_empty());
            assert_eq!(
                state.last.as_ref().unwrap().outcome,
                Some(Outcome::ApprovalRequired)
            );
        }
        let launch = profile(&cfg, "child");
        let work = "independent interactive work";
        let independent = submit(&child, "child-view", 2, work, None, None, &launch).unwrap();
        let asked = question(&registry, &child, "child-view");
        assert_eq!(asked.run, independent.run);
        assert_eq!(asked.tool_call_id, "child-independent");
        let answerable = |q: &Question| q.run == independent.run && q.id == asked.id;
        let answerable = child.questions().iter().any(answerable);
        assert!(
            answerable,
            "independent child work must publish an answerable question"
        );
        assert!(registry.stop(&root, admission.run) != Stop::Stopped);
        assert!(registry.answer(&child, asked.run, asked.id, Approval::Deny));
        let ended = tree_finished(&registry, &child, "child-view");
        assert_eq!(ended.finished.last().unwrap().run, independent.run);
        assert_eq!(
            ended.finished.last().unwrap().outcome,
            Some(Outcome::Completed)
        );
        assert_eq!(grand_peer.finish().len(), 1);
        assert_eq!(child_peer.finish().len(), 4);
        assert_eq!(root_peer.finish().len(), 2);
    }
    #[test]
    fn parent_and_idle_view_admission_race_refuses_stale_idle_and_queues_only_observed_work() {
        // Exercise both serial orders at the admission lock, held open at an
        // approval rather than relying on a scheduler or a timing sleep.
        for parent_first in [false, true] {
            let tmp = tempdir();
            let peer = Peer::start(vec![never_executed("asked"), response(&chat(None))]);
            let cfg = config_at(tmp.path(), &peer.url);
            let launch = Launch::capture(&cfg).unwrap();
            let (registry, child) = idle_child(tmp.path());
            views(&child, &["view"]);
            assert_eq!(child.busy(), None);
            let link = flag();
            let send = || {
                registry.start(
                    child_start(cfg.clone(), &child.path, link.clone(), "c"),
                    None,
                )
            };
            let work = if parent_first {
                Some(send().unwrap())
            } else {
                let independent = "independent prompt";
                submit(&child, "view", 1, independent, Some(0), None, &launch).unwrap();
                None
            };
            let asked = question(&registry, &child, "view");
            assert_eq!(refusal(send()), "SessionBusy");
            // Controls never queue, regardless of their observed run. The
            // idle-only control guard must not change this busy refusal.
            for expected in [None, Some(asked.run), Some(asked.run - 1)] {
                let compact = order(Task::Compact(None), None, expected, false);
                assert_eq!(
                    refusal(child.admit("view", 6, compact, &launch)),
                    "SessionBusy"
                );
            }
            let admit = |id, text, seen, expected| {
                submit(&child, "view", id, text, seen, expected, &launch)
            };
            assert_eq!(
                refusal(admit(2, "stale", None, Some(asked.run - 1))),
                "RuntimeChanged"
            );
            assert_eq!(
                refusal(admit(3, "start only", None, None)),
                "RuntimeChanged"
            );
            let idle = "typed after idle snapshot";
            assert_eq!(refusal(admit(4, idle, Some(0), None)), "RuntimeChanged");
            assert!(poll(&child, "view", 0, 0).unwrap().pending.is_empty());
            let observed = "typed after observing current run";
            let receipt = admit(5, observed, None, Some(asked.run)).unwrap();
            assert!(receipt.queued);
            assert_eq!(receipt.run, asked.run);
            assert!(registry.answer(&child, asked.run, asked.id, Approval::Deny));
            tree_finished(&registry, &child, "view");
            if let Some(work) = work {
                assert_eq!(
                    work.0.child_outcome(work.1).unwrap().unwrap(),
                    Outcome::Completed
                );
            }
            let records = entries(&child.path);
            for (text, count) in [
                ("parent prompt", usize::from(parent_first)),
                ("independent prompt", usize::from(!parent_first)),
                (idle, 0),
                (observed, 1),
            ] {
                assert_eq!(messages(&records, text), count);
            }
            assert_eq!(
                peer.finish().len(),
                2,
                "only one engine executes either admission order"
            );
            link.store(true, Ordering::Release);
            registry.maintain();
        }
    }
    #[test]
    fn ordinary_submit_cannot_restart_an_observed_run_after_it_finishes() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let launch = Launch::capture(&cfg).unwrap();
        let session = viewed(tmp.path());
        lock(&session.state).busy = Some(7);
        let outcome = Some(Outcome::Completed);
        finish_fixture(
            &session,
            Completion {
                outcome,
                ..Default::default()
            },
            true,
        );
        let retarget = submit(
            &session,
            "view",
            1,
            "never retarget",
            Some(0),
            Some(7),
            &launch,
        );
        assert_eq!(refusal(retarget), "RuntimeChanged");
        assert_eq!(session.busy(), None);
        assert!(!session.path.exists());
        assert!(poll(&session, "view", 0, 0).unwrap().pending.is_empty());
    }
    #[test]
    fn parent_cancel_advances_no_view_children_without_joining_a_waiting_parent() {
        let tmp = tempdir();
        let child_peer = Peer::start(vec![never_executed("asked")]);
        let root_peer = Peer::start(vec![delegate("c", "child")]);
        let cfg = tree_config(tmp.path(), &root_peer.url, &child_peer.url, &child_peer.url);
        let (registry, root, accepted) = tree_root(tmp.path(), &cfg, "start child");
        let asked = question(&registry, &root, "root-view");
        let child = registry.session(&root.path.join("agents/c")).unwrap();
        views(&child, &["child-view"]);
        let launch = profile(&cfg, "child");
        let queued = "queued but not executed";
        submit(
            &child,
            "child-view",
            1,
            queued,
            None,
            Some(asked.run),
            &launch,
        )
        .unwrap();
        child.detach("child-view");
        // The first cancel leaves the running child be; the second stops it.
        assert_eq!(
            registry.stop(&root, accepted.run),
            Stop::Waiting { children: 1 }
        );
        assert_eq!(root.busy(), Some(accepted.run));
        assert!(child.questions().iter().any(|q| q.id == asked.id));
        assert_eq!(registry.stop(&root, accepted.run), Stop::AlreadyStopping);
        // Direct child actions also close immediately, before maintenance
        // has had a chance to stop its exact engine.
        assert!(!registry.answer(&child, asked.run, asked.id, Approval::AllowOnce));
        let late = submit(
            &child,
            "child-view",
            2,
            "too late",
            None,
            Some(asked.run),
            &launch,
        );
        assert_eq!(refusal(late), "RuntimeStopping");
        // Simulate a routed answer that already passed the registry check,
        // then waited on the child's machine lock until cancellation won.
        let answered_after_cancel = child.answer(asked.run, asked.id, Approval::Deny);
        let ended = tree_finished(&registry, &root, "root-view");
        assert!(!answered_after_cancel);
        assert_eq!(
            ended.finished.last().unwrap().error.as_deref(),
            Some("Cancelled")
        );
        // The parent did not join its child: the child's own stop lands next.
        spin("the cancelled child did not stop", || {
            registry.maintain();
            child.busy().is_none().then_some(())
        });
        assert!(!registry.answer(&root, asked.run, asked.id, Approval::AllowOnce));
        views(&child, &["recover"]);
        let returned = poll(&child, "recover", 0, 0).unwrap();
        assert_eq!(texts_of(&returned), [queued]);
        assert_eq!(root_peer.finish().len(), 1);
        assert_eq!(child_peer.finish().len(), 1);
    }
    fn texts_of(update: &Update) -> Vec<&str> {
        update.returned.iter().map(|r| r.text.as_str()).collect()
    }
    #[test]
    fn a_first_cancel_ends_the_parents_work_and_the_run_ends_when_its_child_does() {
        let tmp = tempdir();
        let child_peer = Peer::start(vec![never_executed("asked"), response(&chat(None))]);
        let root_peer = Peer::start(vec![delegate("c", "child")]);
        let cfg = tree_config(tmp.path(), &root_peer.url, &child_peer.url, &child_peer.url);
        let (registry, root, accepted) = tree_root(tmp.path(), &cfg, "start child");
        let asked = question(&registry, &root, "root-view");
        let child = registry.session(&root.path.join("agents/c")).unwrap();
        assert_eq!(
            registry.stop(&root, accepted.run),
            Stop::Waiting { children: 1 }
        );
        // The parent's `agent wait` is cancelled, never its child: the
        // child's question still takes an answer, and its turn goes on.
        assert_eq!(root.busy(), Some(accepted.run));
        assert_eq!(child.busy(), Some(asked.run));
        assert!(registry.answer(&root, asked.run, asked.id, Approval::Deny));
        let ended = tree_finished(&registry, &root, "root-view");
        assert_eq!(
            ended.finished.last().unwrap().error.as_deref(),
            Some("Cancelled")
        );
        assert_eq!(root_peer.finish().len(), 1);
        assert_eq!(child_peer.finish().len(), 2, "the child finished its turn");
    }
    #[test]
    fn idle_direct_child_work_is_unlinked_and_old_parent_cancellation_cannot_retarget_it() {
        let tmp = tempdir();
        let replies = vec![
            response(&chat(None)),
            never_executed("independent"),
            response(&chat(None)),
        ];
        let peer = Peer::start(replies);
        let cfg = config_at(tmp.path(), &peer.url);
        let (registry, child) = idle_child(tmp.path());
        let link = flag();
        let work = registry.start(
            child_start(cfg.clone(), &child.path, link.clone(), "c"),
            None,
        );
        let work = work.unwrap();
        views(&child, &["view"]);
        tree_finished(&registry, &child, "view");
        assert_eq!(
            work.0.child_outcome(work.1).unwrap().unwrap(),
            Outcome::Completed
        );
        let launch = Launch::capture(&cfg).unwrap();
        let independent =
            submit(&child, "view", 2, "independent prompt", None, None, &launch).unwrap();
        let asked = question(&registry, &child, "view");
        link.store(true, Ordering::Release);
        work.0.stop_child_interval(work.1);
        registry.maintain();
        assert_eq!(child.busy(), Some(independent.run));
        assert!(!lock(&child.state).handle.as_ref().unwrap().stopped());
        assert!(child.stop(independent.run - 1) != Stop::Stopped);
        assert!(!child.answer(independent.run - 1, asked.id, Approval::AllowOnce));
        assert!(child.answer(independent.run, asked.id, Approval::Deny));
        tree_finished(&registry, &child, "view");
        assert_eq!(peer.finish().len(), 3);
    }
    #[test]
    fn linked_work_waits_through_the_accepted_followup_and_retains_mcp_until_parent_end() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let cfg = config_at(tmp.path(), &peer.url);
        let (registry, child) = idle_child(tmp.path());
        let servers = Arc::downgrade(lock(&child.machine).servers.as_ref().unwrap());
        let work = child.fixture_child();
        let flag = flag();
        let link = link("c", flag.clone());
        let (sender, received) = std::sync::mpsc::channel();
        pin(&child, work.1, &link, move || {
            let _ = sender.send(());
        });
        {
            let mut machine = lock(&child.machine);
            machine.cfg = Some(cfg);
            let mut state = lock(&child.state);
            state.busy = Some(next_run().unwrap());
            state.pinned = true;
            state.link = Some(link);
            state.pending.push_back(prompt(1, "late typed message"));
        }
        finish_fixture(&child, completed(Some(0)), true);
        registry.maintain();
        let idle = "one run ending is not the child session's idle boundary";
        assert!(work.0.child_running(work.1), "{idle}");
        assert!(child.busy().is_some());
        views(&child, &["view"]);
        tree_finished(&registry, &child, "view");
        registry.maintain();
        assert_eq!(
            work.0.child_outcome(work.1).unwrap().unwrap(),
            Outcome::Completed
        );
        received.recv_timeout(HANG).unwrap();
        assert_eq!(received.try_iter().count(), 0, "exactly one end callback");
        child.detach("view");
        drop(child);
        registry.maintain();
        let kept = "idle linked MCP ownership survives losing every child view";
        assert!(servers.upgrade().is_some(), "{kept}");
        flag.store(true, Ordering::Release);
        // The parent's end also drops its handle on the child.
        drop(work);
        spin("idle worker did not release linked MCP ownership", || {
            registry.maintain();
            registry.reaper.drain();
            servers.upgrade().is_none().then_some(())
        });
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn full_cleanup_capacity_refuses_environment_swap_without_stopping_live_mcp() {
        let tmp = tempdir();
        let mut cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let old_variables = cfg.variables.clone();
        let clock = Clock::test(None);
        let reaper = Reaper::new(Clock::test(None), None).unwrap();
        let session = Session::registered(
            tmp.path().join("session"),
            None,
            clock.clone(),
            Weak::new(),
            true,
            reaper.clone(),
            "synthetic-authority".into(),
            None,
        );
        views(&session, &["view"]);
        lock(&session.machine).variables = Some(old_variables.clone());
        let servers = lock(&session.machine).servers.as_ref().unwrap().clone();
        let received = tmp.path().join("mcp-received");
        let clock_path = tmp.path().join("clock");
        let test = "execution::tools::tests::environment_server";
        let command = lh_testkit::mcp_command(test, &received, &clock_path, "2025-06-18");
        let homes = [
            "HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
        ];
        let launch = lh_host::mcp::Launch {
            program: Path::new(&command[0]),
            args: &command[1..],
            environment: homes
                .map(|name| (name.into(), tmp.path().as_os_str().to_owned()))
                .into(),
            directory: None,
            logs: None,
        };
        let flag = lh_host::cancel::Flag::new(false);
        let until = (clock.now() + std::time::Duration::from_secs(60), &flag);
        assert!(
            !servers
                .tools("kept", &launch, false, until)
                .unwrap()
                .tools
                .is_empty()
        );
        let (entered, release) = reaper.pause();
        let retire = || {
            reaper
                .try_retire(&Arc::new(Servers::new(clock.clone())))
                .unwrap()
        };
        retire();
        entered.recv_timeout(HANG).unwrap();
        (1..32).for_each(|_| retire());
        let changed = vec![("NEW_LAUNCH".into(), "changed".into())];
        cfg.variables = Arc::new(Variables::new(changed));
        let launched = Launch::capture(&cfg).unwrap();
        let swap = submit(&session, "view", 1, "must refuse", Some(0), None, &launched);
        assert_eq!(refusal(swap), "RuntimeResourceLimit");
        {
            let machine = lock(&session.machine);
            assert!(Arc::ptr_eq(machine.servers.as_ref().unwrap(), &servers));
            assert!(Arc::ptr_eq(
                machine.variables.as_ref().unwrap(),
                &old_variables
            ));
        }
        assert!(session.busy().is_none());
        let echo = ("echo", &serde_json::Map::new());
        let answer = servers.call("kept", &launch, echo, until).unwrap();
        assert_eq!(answer["content"][0]["text"], "{}");
        let initialized = lh_testkit::records(&received);
        assert_eq!(
            initialized
                .iter()
                .filter(|m| m["method"] == "initialize")
                .count(),
            1
        );
        release.send(()).unwrap();
        reaper.drain();
        session.shutdown();
        reaper.drain();
    }
    #[test]
    fn headless_child_ask_uses_the_common_owner_without_socket_or_approver() {
        let tmp = tempdir();
        let child_peer = Peer::start(vec![never_executed("asked")]);
        let root_peer = Peer::start(vec![delegate("c", "child"), response(&chat(None))]);
        let cfg = tree_config(tmp.path(), &root_peer.url, &child_peer.url, &child_peer.url);
        let clock = Clock::test(None);
        let host = crate::Host::new(None, clock.clone()).unwrap();
        let servers = Servers::new(clock.clone());
        let mut emit = |_| Ok(());
        let mut sink = crate::execution::Fixture {
            registry: Some(host.registry.clone()),
            ..crate::execution::Fixture::new(&mut emit, &servers)
        };
        let path = tmp.path().join("parent");
        let outcome = crate::execution::run_fixture(
            &cfg,
            &Task::Prompt("delegate".into()),
            &path,
            &mut NativeHost::default(),
            None,
            &mut sink,
            &lh_host::cancel::Flag::new(false),
            &clock,
        )
        .unwrap();
        assert_eq!(outcome, Outcome::ApprovalRequired);
        assert!(!lh_host::client::socket_path(tmp.path()).unwrap().exists());
        let asked =
            |r: &serde_json::Value| r["type"] == "done" && r["outcome"] == "approval_required";
        assert!(
            lh_testkit::records(&path.join("agents/c/conversation.jsonl"))
                .iter()
                .any(asked)
        );
        assert_eq!(child_peer.finish().len(), 1);
        assert_eq!(root_peer.finish().len(), 2);
    }
    #[test]
    fn preflight_stale_log_and_refused_writer_finish_without_recording_done() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let cfg = config_at(tmp.path(), &format!("{}/chat/completions", peer.url));
        let launch = Launch::capture(&cfg).unwrap();
        let session = viewed(tmp.path());
        submit(&session, "view", 1, "baseline", Some(0), None, &launch).unwrap();
        let completed = finished(&session, "view");
        assert_eq!(completed.finished.len(), 1);
        assert!(completed.finished[0].recorded);
        assert_eq!(completed.finished[0].outcome, Some(Outcome::Completed));
        assert_eq!(count(&entries(&session.path), "done"), 1);
        let before = fs::read(session.path.join(LOG)).unwrap();
        let cutoff = completed.log_end.unwrap();
        assert_eq!(cutoff, before.len() as u64);
        let mut finished_cursor = completed.finished_cursor;
        for (index, error) in ["SessionChanged", "SessionBusy"].into_iter().enumerate() {
            let writer = (error == "SessionBusy").then(|| {
                // A non-cooperating replacement invalidates the old locked inode;
                // a genuine foreign writer can then own the new log at this path.
                let replacement = session.path.join("replacement.jsonl");
                fs::write(&replacement, &before).unwrap();
                fs::rename(replacement, session.path.join(LOG)).unwrap();
                session::Session::existing(&session.path).unwrap()
            });
            let seen = Some(if writer.is_some() { cutoff } else { cutoff - 1 });
            let text = format!("refused-{index}\ncomplete input");
            let held = format!("held-{index}\ncomplete input");
            let held_id = lock(&session.state)
                .admissions
                .push(
                    held.clone(),
                    0,
                    route(key(&client_of("view"), index as u64 + 2), held.len()),
                )
                .unwrap();
            let refusal =
                refused_scripted(&session, "view", index as u64 + 2, &text, seen, &launch);
            {
                let state = lock(&session.state);
                assert_eq!(state.admissions.routes.len(), 1);
                assert!(state.admissions.routes.contains_key(&held_id));
                assert_eq!(state.admissions.queued[0].1.text, held);
            }
            lock(&session.state).admissions.remove(held_id);
            assert_eq!(refusal.error.as_deref(), Some(error));
            let update = idle_after(&session, "view", finished_cursor);
            assert_eq!(update.finished.len(), 1);
            let failed = &update.finished[0];
            assert_eq!(failed.run, refusal.run);
            assert!(!failed.recorded);
            assert_eq!(failed.outcome, None);
            assert_eq!(failed.error.as_deref(), Some(error));
            assert_eq!(failed.log_end, Some(cutoff));
            assert_eq!(update.log_end, Some(cutoff));
            assert_eq!(fs::read(session.path.join(LOG)).unwrap(), before);
            assert!(
                update.returned.is_empty(),
                "unaccepted text still belongs to the caller"
            );
            finished_cursor = update.finished_cursor;
            drop(writer);
        }
        assert_eq!(
            peer.finish().len(),
            1,
            "preflight errors must not request inference"
        );
    }
    fn idle_after(session: &Session, view: &str, after: u64) -> Update {
        spin("preflight refusal did not finish", || {
            Some(poll(session, view, after, 0).unwrap()).filter(|update| update.busy.is_none())
        })
    }
    #[test]
    fn scripted_fence_uses_complete_end_before_successful_current_version_torn_tail_repair() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let session = owner_at(tmp.path());
        views(&session, &["script"]);
        submit(&session, "script", 1, "prior run", Some(0), None, &launch).unwrap();
        let prior = finished(&session, "script");
        assert_eq!(prior.finished[0].outcome, Some(Outcome::Completed));
        let intact = fs::read(session.path.join(LOG)).unwrap();
        let before = intact.len() as u64;
        let mut damaged = intact.clone();
        damaged.extend_from_slice(br#"{"type":"message","message":{"role":"assistant""#);
        fs::write(session.path.join(LOG), &damaged).unwrap();
        let admit = order(Task::Prompt("own scripted input".into()), None, None, true);
        let admission = session.admit("script", 2, admit, &launch).unwrap();
        assert_eq!(admission.log_end, Some(before));
        assert!(before < damaged.len() as u64);
        let ended = finished(&session, "script");
        let own = ended
            .finished
            .iter()
            .find(|done| done.run == admission.run)
            .unwrap();
        assert_eq!(own.outcome, Some(Outcome::Completed));
        assert!(own.error.is_none());
        assert!(own.recorded);
        let start = admission.log_end.unwrap();
        let appended = interval(&session, admission.run, start, own.log_end.unwrap());
        assert!(said(&appended, "own scripted input"));
        assert!(!said(&appended, "prior run"));
        let completed = Some(Outcome::Completed);
        let last = appended.last().map(|(_, record)| record);
        assert!(matches!(last, Some(Record::Done { outcome, .. }) if *outcome == completed));
        assert_eq!(
            fs::read(session.path.join("damaged-1.jsonl")).unwrap(),
            damaged
        );
        assert!(
            fs::read(session.path.join(LOG))
                .unwrap()
                .starts_with(&intact)
        );
        assert_eq!(peer.finish().len(), 2);
    }
    #[test]
    fn scripted_stale_preflight_fence_excludes_unseen_prior_run_records() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let session = viewed(tmp.path());
        views(&session, &["script"]);
        submit(
            &session,
            "view",
            1,
            "observed prior run",
            Some(0),
            None,
            &launch,
        )
        .unwrap();
        let observed = finished(&session, "view").log_end;
        submit(
            &session,
            "view",
            2,
            "unseen prior run",
            observed,
            None,
            &launch,
        )
        .unwrap();
        let current = finished(&session, "view").log_end;
        assert!(current.unwrap() > observed.unwrap());
        let before = fs::read(session.path.join(LOG)).unwrap();
        let stale = "stale scripted input";
        let refusal = refused_scripted(&session, "script", 1, stale, observed, &launch);
        let update = idle_after(&session, "script", refusal.run - 1);
        assert_eq!(update.finished.len(), 1);
        let own = &update.finished[0];
        assert_eq!(own.run, refusal.run);
        assert_eq!(own.error.as_deref(), Some("SessionChanged"));
        assert!(!own.recorded);
        assert!(own.done.is_some());
        assert_eq!(own.log_end, current);
        let end = own.log_end.unwrap();
        assert!(interval(&session, refusal.run, current.unwrap(), end).is_empty());
        assert_eq!(fs::read(session.path.join(LOG)).unwrap(), before);
        assert!(!session.path.join("damaged-1.jsonl").exists());
        assert!(update.returned.is_empty());
        assert_eq!(
            peer.finish().len(),
            2,
            "a stale start must not call the provider"
        );
    }
    #[test]
    fn finished_and_undelivered_scripted_input_are_published_atomically() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        views(&session, &["script"]);
        let run = next_run().unwrap();
        let text = "full\nundelivered scripted prompt";
        let mut input = prompt(1, text);
        input.receipt.client = "script".into();
        input.recipient = Some("script".into());
        let receipt = input.receipt.clone();
        {
            let mut state = lock(&session.state);
            state.busy = Some(run);
            state.set_initial(Some(input));
        }
        let observed = Arc::new(AtomicBool::new(false));
        let checked = observed.clone();
        let reader = Arc::downgrade(&session);
        *lock(&session.after_finish_publish) = Some(Box::new(move || {
            // Deterministically poll just after the publication lock drops,
            // while the worker still holds machine: the old race window.
            let reader = reader.upgrade().unwrap();
            let update = projection_poll(&reader, "script", 0, 0).unwrap();
            assert_eq!(update.finished.len(), 1);
            assert_eq!(update.finished[0].run, run);
            assert_eq!(update.returned.len(), 1);
            assert_eq!(update.returned[0].receipt, receipt);
            assert_eq!(update.returned[0].text, text);
            projection_ack(&reader, "script", update.returned_cursor).unwrap();
            checked.store(true, Ordering::Release);
        }));
        let error = Some("SyntheticPreflight".into());
        finish_fixture(
            &session,
            Completion {
                error,
                seen: Some(0),
                ..Default::default()
            },
            true,
        );
        assert!(observed.load(Ordering::Acquire));
        assert!(lock(&session.state).returned.is_empty());
        assert_eq!(lock(&session.state).returned_bytes, 0);
        session.detach("script");
        assert!(
            !session.retained(),
            "completed recovery must not retain runtime"
        );
    }
    #[test]
    fn scripted_preflight_preserves_original_transient_done_details_without_debug_disclosure() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let path = tmp.path().join("session");
        lh_host::file::create_dir(&path).unwrap();
        let header =
            json!({"type":"session", "version":0, "shell":["/bin/sh","-c"], "created_ms":0});
        let mut bytes = serde_json::to_vec(&header).unwrap();
        bytes.push(b'\n');
        lh_host::file::create_file(&path.join(LOG), &bytes).unwrap();
        let session = opened(path, tmp.path());
        views(&session, &["script"]);
        let seen = Some(bytes.len() as u64);
        let launch = Launch::capture(&cfg).unwrap();
        let refusal = refused_scripted(
            &session,
            "script",
            1,
            "refused before inference",
            seen,
            &launch,
        );
        // The negative protocol variant preserves original local-only facts.
        let encoded =
            json::encode(&lh_host::client::Reply::Refused(refusal), REPLAY_BYTES).unwrap();
        let lh_host::client::Reply::Refused(refusal) = json::parse(&encoded).unwrap() else {
            panic!("refusal changed protocol variant");
        };
        let update = finished(&session, "script");
        // Exercise the transport serialization as well as the owner capture.
        let status: Status =
            json::parse(&json::encode(&update.status, REPLAY_BYTES).unwrap()).unwrap();
        let update = self::update(&session, "script", 0, status);
        let failed = &update.finished[0];
        assert_eq!(failed.run, refusal.run);
        assert!(!failed.recorded);
        assert_eq!(failed.error.as_deref(), Some("UnsupportedVersion"));
        assert_eq!(refusal.error, failed.error);
        let done = |done: &Option<Record>| serde_json::to_value(done).unwrap();
        assert_eq!(done(&refusal.done), done(&failed.done));
        let diagnostic = failed.diagnostic.as_ref().unwrap();
        assert!(diagnostic.report.contains("\n  found: 0"));
        assert!(
            diagnostic
                .report
                .contains(&format!("\n  expected: {}", session::VERSION))
        );
        assert!(diagnostic.files.is_none());
        assert!(!format!("{failed:?}").contains("found: 0"));
        assert_eq!(failed.log_end, None);
        use lh_core::error::Fact::Detail;
        let next = "format 0: open with the previous lh build";
        let error = Error::new("UnsupportedVersion")
            .with(Detail("found", "0".into()))
            .with(Detail("next", next.into()))
            .with(Detail("expected", session::VERSION.to_string()));
        let expected = crate::record::Failure::of::<Outcome>(&Err(error));
        let Some(Record::Done {
            error, detail, at, ..
        }) = &failed.done
        else {
            panic!("preflight failure lost its original Done");
        };
        assert_eq!(error, &expected.error);
        assert_eq!(detail, &expected.detail);
        assert!(at.as_deref().unwrap().contains("src/session.rs:"));
        assert!(!format!("{failed:?}").contains(detail.as_deref().unwrap()));
        assert!(update.questions.is_empty());
        assert!(update.returned.is_empty());
        assert_eq!(fs::read(session.path.join(LOG)).unwrap(), bytes);
    }
    #[test]
    fn failed_leftovers_return_full_text_per_receipt_and_require_ack_before_reuse() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        views(&session, &["reader"]);
        let texts = ["first\nsecond\n", "another\nfull prompt"];
        {
            let _machine = lock(&session.machine);
            let mut state = lock(&session.state);
            state.busy = Some(1);
            for (index, text) in texts.iter().enumerate() {
                state.pending.push_back(prompt(index as u64 + 1, text));
            }
        }
        finish_fixture(&session, cancelled(Some(0)), true);
        let update = projection_poll(&session, "reader", 0, 0).unwrap();
        assert_eq!(update.busy, None);
        assert_eq!(texts_of(&update), texts);
        assert_ne!(
            update.returned[0].receipt.client,
            update.returned[1].receipt.client
        );
        session.resident_facts();
        assert!(
            !session.retained(),
            "journal-backed recovery does not pin the owner"
        );
        assert_eq!(returned_texts(&session, "reader", 0).len(), 2);
        // The delivery claim this view took does not expire: polling again
        // with the same returned cursor leaves the text with its holder.
        let (after, returned) = (update.finished_cursor, update.returned_cursor);
        assert!(
            projection_poll(&session, "reader", after, returned)
                .unwrap()
                .returned
                .is_empty()
        );
        session.resident_facts();
        assert!(!session.retained());
        assert!(!session.answer(1, 1, Approval::AllowOnce));
        assert!(session.stop(1) != Stop::Stopped);
    }
    #[test]
    fn pending_snapshot_survives_lost_input_and_done_replay_without_recovery_side_effects() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        views(&session, &["client-1", "client-2", "other"]);
        fs::create_dir(&session.path).unwrap();
        fs::write(session.path.join(LOG), b"durable record\n").unwrap();
        let end = log_len(&session.path);
        let parent = Receipt {
            input: 7,
            client: "parent".into(),
            id: 7,
        };
        let (first, second) = (
            prompt(1, "PRIVATE-QUEUED-TEXT"),
            prompt(2, "PRIVATE-QUEUED-TEXT"),
        );
        let expected = vec![
            parent.clone(),
            first.receipt.clone(),
            second.receipt.clone(),
        ];
        let remaining = second.receipt.clone();
        {
            let _machine = lock(&session.machine);
            let mut state = lock(&session.state);
            state.busy = Some(7);
            let mut initial = initial(7, "PRIVATE-PARENT-PROMPT", true);
            (initial.recipient, initial.receipt) = (None, parent);
            state.set_initial(Some(initial));
            state.set_waiting(VecDeque::from([first, second]));
        }
        let private = |status: &Status| {
            String::from_utf8(json::encode(status, REPLAY_BYTES).unwrap())
                .unwrap()
                .contains("PRIVATE-")
        };
        let initial = projection_poll(&session, "other", 0, 0).unwrap();
        assert_eq!(initial.pending, expected);
        assert!(!private(&initial.status));
        let bytes = json::encode(&initial.status, REPLAY_BYTES).unwrap();
        assert_eq!(json::parse::<Status>(&bytes).unwrap().queued, expected);
        {
            let mut state = lock(&session.state);
            let id = state.initial().unwrap().id();
            deliver(&mut state, Some(&id), user("PRIVATE-PARENT-PROMPT"), end);
        }
        // The fixture changes state behind the owner: it says so.
        session.signal.bump();
        assert_eq!(
            projection_poll(&session, "other", 0, 0).unwrap().pending,
            expected[1..]
        );
        {
            let _machine = lock(&session.machine);
            let mut state = lock(&session.state);
            let id = state.waiting().next().unwrap().id();
            deliver(&mut state, Some(&id), user("PRIVATE-QUEUED-TEXT"), end);
            // Exact follow-up start state: the remaining accepted receipt
            // becomes initial, retaining its old admission identity/run.
            let accepted: Vec<_> = state.waiting().map(Prompt::accepted).collect();
            let accepted: Vec<_> = accepted.into_iter().map(|input| input.text).collect();
            assert_eq!(accepted, ["PRIVATE-QUEUED-TEXT"]);
            let launch = state.waiting().next().map(Prompt::id);
            state.launch = launch;
            state.busy = Some(8);
        }
        session.signal.bump();
        let after_consume = projection_poll(&session, "other", 0, 0).unwrap();
        assert_eq!(after_consume.busy, Some(8));
        assert_eq!(
            after_consume.pending.as_slice(),
            std::slice::from_ref(&remaining),
            "follow-up does not rewrite receipt identity"
        );
        assert!(!private(&after_consume.status));
        {
            let mut state = lock(&session.state);
            let done = Record::done(&Err(Error::new(Error::CANCELLED)), 0);
            state.event(Event::Record(done), end).unwrap();
            let end = Completion {
                recorded: true,
                ..cancelled(state.log_end)
            };
            drop(state);
            finish_fixture(&session, end, true);
        }
        session.maintain();
        let after_finish = projection_poll(&session, "other", 0, 0).unwrap();
        assert!(after_finish.busy.is_none());
        assert!(after_finish.pending.is_empty());
        let unclaimed = "snapshot does not claim an attached origin's input";
        assert!(after_finish.returned.is_empty(), "{unclaimed}");
        assert_eq!(lock(&session.state).returned.len(), 1);
        let recovered = projection_poll(&session, "client-2", 0, 0).unwrap();
        assert_eq!(recovered.returned.len(), 1);
        assert_eq!(recovered.returned[0].receipt, remaining);
        assert_eq!(recovered.returned[0].text, "PRIVATE-QUEUED-TEXT");
        projection_poll(&session, "other", 0, 0).unwrap();
        let kept = lock(&session.state).returned.len();
        assert_eq!(kept, 1, "another snapshot cannot acknowledge recovery");
        assert!(returned_texts(&session, "client-2", recovered.returned_cursor).is_empty());
    }

    #[test]
    fn undelivered_parent_snapshot_identity_never_becomes_a_view_return() {
        let tmp = tempdir();
        let session = viewed(tmp.path());
        let mut initial = initial(9, "parent-only text", true);
        initial.recipient = None;
        let parent = initial.receipt.clone();
        {
            let mut state = lock(&session.state);
            state.busy = Some(9);
            state.set_initial(Some(initial));
        }
        assert_eq!(poll(&session, "view", 0, 0).unwrap().pending, [parent]);
        finish_fixture(&session, cancelled(None), true);
        let ended = poll(&session, "view", 0, 0).unwrap();
        assert!(ended.pending.is_empty());
        assert!(ended.returned.is_empty());
        assert!(lock(&session.state).returned.is_empty());
    }
    #[test]
    fn returns_belong_to_the_attached_origin_and_orphans_remain_recoverable() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        views(&session, &["client-1", "client-2", "other"]);
        let second = prompt(2, "second\nfull text").receipt;
        let prompts = [
            prompt(1, "first\nfull text"),
            prompt(2, "second\nfull text"),
        ];
        lock(&session.state).project_returned(VecDeque::from(prompts));
        let other = projection_poll(&session, "other", 0, 0).unwrap();
        assert!(other.returned.is_empty());
        let unacknowledged = "polling another view must not advance its acknowledgment";
        assert_eq!(other.returned_cursor, 0, "{unacknowledged}");
        assert_eq!(
            refusal(projection_poll(&session, "other", 0, 2)),
            "RecoveryObsolete"
        );
        let first = projection_poll(&session, "client-1", 0, 0).unwrap();
        assert_eq!(texts_of(&first), ["first\nfull text"]);
        assert!(returned_texts(&session, "client-1", first.returned_cursor).is_empty());
        // A stalled attached origin keeps its input without monopolizing
        // admission while the combined recovery reservation has room.
        let original = projection_poll(&session, "client-2", 0, 0).unwrap();
        assert_eq!(original.returned[0].receipt, second);
        session.detach("client-2"); // its delivered response was never acknowledged
        let claimed = projection_poll(&session, "other", 0, 0).unwrap();
        assert_eq!(claimed.returned.len(), 1);
        assert_eq!(claimed.returned[0].receipt, second);
        assert_eq!(claimed.returned[0].text, "second\nfull text");
        assert!(returned_texts(&session, "client-1", first.returned_cursor).is_empty());
        session.detach("other"); // losing the recovering view also loses no text
        views(&session, &["recovery"]);
        let recovered = projection_poll(&session, "recovery", 0, 0).unwrap();
        assert_eq!(recovered.returned[0].receipt, second);
        assert_ne!(
            recovered.returned[0].sequence,
            original.returned[0].sequence
        );
        assert_eq!(recovered.returned[0].text, "second\nfull text");
        session.resident_facts();
        assert!(
            !session.retained(),
            "journal-backed recovery does not pin the owner"
        );
        assert!(returned_texts(&session, "recovery", recovered.returned_cursor).is_empty());
        session.resident_facts();
        assert!(!session.retained());
    }
    #[test]
    fn acknowledgments_refuse_unoffered_and_wrong_view_generations_without_losing_text() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        views(&session, &["client-1", "client-2", "other"]);
        let mut third = prompt(3, "third\nwhole text");
        third.recipient = Some("client-1".into());
        let prompts = [
            prompt(1, "first\nwhole text"),
            prompt(2, "second\nwhole text"),
            third,
        ];
        lock(&session.state).project_returned(VecDeque::from(prompts));
        let bytes = lock(&session.state).returned_bytes;
        assert_eq!(
            refusal(projection_ack(&session, "client-1", u64::MAX)),
            "RecoveryObsolete"
        );
        let offered = projection_poll(&session, "client-1", 0, 0).unwrap();
        let inputs: Vec<_> = offered.returned.iter().map(|r| r.receipt.input).collect();
        assert_eq!(inputs, [1, 3]);
        let generation = offered.returned_cursor;
        assert!(offered.returned.iter().all(|r| r.sequence == generation));
        assert_eq!(
            refusal(projection_ack(&session, "other", generation)),
            "RecoveryObsolete"
        );
        assert_eq!(lock(&session.state).returned_bytes, bytes);
        projection_ack(&session, "client-1", generation).unwrap();
        projection_ack(&session, "client-1", generation).unwrap();
        assert_eq!(lock(&session.state).returned.len(), 1);
        let second = projection_poll(&session, "client-2", 0, 0).unwrap();
        assert_eq!(second.returned[0].text, "second\nwhole text");
        projection_ack(&session, "client-2", second.returned_cursor).unwrap();
        assert!(lock(&session.state).returned.is_empty());
        assert_eq!(lock(&session.state).returned_bytes, 0);
    }
    #[test]
    fn nonclaiming_poll_offers_owned_input_but_leaves_orphans_for_other_views() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        views(&session, &["browser", "other"]);
        let mut owned = prompt(2, "browser-owned\nwhole text");
        owned.recipient = Some("browser".into());
        let prompts = [prompt(1, "orphan\nwhole text"), owned];
        lock(&session.state).project_returned(VecDeque::from(prompts));
        let idle = projection_poll_claim(&session, "browser", 0, 0, false).unwrap();
        assert_eq!(texts_of(&idle), ["browser-owned\nwhole text"]);
        assert!(lock(&session.state).returned[0].recipient.is_none());
        projection_ack(&session, "browser", idle.returned_cursor).unwrap();
        assert_eq!(returned_texts(&session, "other", 0), ["orphan\nwhole text"]);
        assert_eq!(lock(&session.state).returned.len(), 1);
    }
    #[test]
    fn late_orphan_waits_for_next_frozen_generation_and_old_ack_covers_only_applied_ids() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        views(&session, &["client-1", "client-2"]);
        let prompts = [
            prompt(1, "older orphan\nwhole text"),
            prompt(2, "already offered\nwhole text"),
        ];
        lock(&session.state).project_returned(VecDeque::from(prompts));
        let first = projection_poll(&session, "client-2", 0, 0).unwrap();
        assert_eq!(first.returned.len(), 1);
        session.detach("client-1");
        let later = projection_poll(&session, "client-2", 0, 0).unwrap();
        assert_eq!(later.returned, first.returned, "frozen offer cannot extend");
        projection_ack(&session, "client-2", first.returned_cursor).unwrap();
        let next = projection_poll(&session, "client-2", 0, first.returned_cursor).unwrap();
        assert_eq!(texts_of(&next), ["older orphan\nwhole text"]);
        assert_ne!(next.returned_cursor, first.returned_cursor);
        projection_ack(&session, "client-2", first.returned_cursor).unwrap();
        let kept = lock(&session.state).returned.len();
        assert_eq!(kept, 1, "completed retry cannot retire next batch");
        projection_ack(&session, "client-2", next.returned_cursor).unwrap();
        assert!(lock(&session.state).returned.is_empty());
    }
    #[test]
    fn ledger_backpressure_counts_recovered_and_busy_inputs_without_ram_reservations() {
        for bytes in [false, true] {
            let tmp = tempdir();
            let (peer, arrival, release) = held_peer(chats(3), 0);
            let cfg = config_at(tmp.path(), &peer.url);
            let launch = Launch::capture(&cfg).unwrap();
            let path = tmp.path().join("session");
            let mut seed = started_log(&path, &cfg);
            let bodies = if bytes {
                vec!["p".repeat(PROMPT_LIMIT), "p".repeat(PROMPT_LIMIT - 1)]
            } else {
                vec!["p".into(); lh_core::input::PENDING_LIMIT - 1]
            };
            let count = bodies.len();
            for (n, text) in bodies.into_iter().enumerate() {
                seed.append_with(accepted(n as u64 + 1, text), session::journal::Sync::Later)
                    .unwrap();
            }
            seed.journal
                .fence(session::journal::Fence::Accepted)
                .unwrap();
            let seen = seed.bytes();
            let recovered = seed.history.inputs.pending().cloned().collect::<Vec<_>>();
            drop(seed);
            let owner = opened(path.clone(), tmp.path());
            views(&owner, &["view"]);
            let initial = submit(&owner, "view", 1, "i", Some(seen), None, &launch).unwrap();
            arrival.recv_timeout(HANG).unwrap();
            let queued = submit(&owner, "view", 2, "x", None, Some(initial.run), &launch).unwrap();
            assert!(queued.queued);
            let before = fs::read(path.join(LOG)).unwrap();
            let overflow = submit(
                &owner,
                "view",
                3,
                "overflow",
                None,
                Some(initial.run),
                &launch,
            );
            assert_eq!(refusal(overflow), "InputPendingLimit");
            assert_eq!(fs::read(path.join(LOG)).unwrap(), before);
            let status = st(&owner, "view");
            assert_eq!(status.busy, Some(initial.run));
            assert!(
                !status.log_failed,
                "pre-write rejection is not a storage fault"
            );
            assert!(
                status
                    .warnings
                    .iter()
                    .all(|(_, warning)| !warning.starts_with(turn::LOG_FAILED))
            );
            assert_eq!(status.queued, [queued.prompt_receipt().unwrap().clone()]);
            // x is consumed in this run. Once its byte/slot is free, y arrives after
            // the last delivery and must start a durable-Done follow-up. Recovered seed
            // inputs must not run in either interval.
            let weak = Arc::downgrade(&owner);
            *lock(&owner.before_finish) = Some(Box::new(move || {
                queue_at_boundary(&weak.upgrade().unwrap(), "view", 4, "y");
            }));
            release.send(()).unwrap();
            let end = finished(&owner, "view");
            assert!(!end.status.log_failed);
            assert_eq!(end.finished.len(), 1);
            assert!(
                end.finished[0].run > initial.run,
                "the follow-up actually ran"
            );
            assert!(
                end.finished[0].recorded,
                "completion must reach the journal"
            );
            assert_eq!(end.finished[0].outcome, Some(Outcome::Completed));
            assert!(end.finished[0].error.is_none());
            assert!(end.pending.is_empty());
            assert_eq!(end.returned.len(), count);
            let history = folded(&path);
            assert_eq!(history.turns, 2);
            assert!(!history.open);
            let users = history
                .messages
                .iter()
                .filter(|message| message.role == Role::User);
            let users: Vec<_> = users
                .map(|message| message.content.as_deref().unwrap())
                .collect();
            assert_eq!(
                users,
                ["i", "x", "y"],
                "only the originating and explicitly admitted inputs run"
            );
            let pending: Vec<_> = history.inputs.pending().cloned().collect();
            let unchanged = "recovered identities, whole bodies and delivery fences stay unchanged";
            assert_eq!(pending, recovered, "{unchanged}");
            let held = history
                .inputs
                .pending()
                .map(|p| p.text.len())
                .sum::<usize>();
            assert_eq!(
                held,
                if bytes {
                    lh_core::input::PENDING_BYTES - 1
                } else {
                    count
                }
            );
            assert_eq!(peer.finish().len(), 3, "recovered inputs are not replayed");
        }
    }
    #[test]
    fn attachment_name_initializes_only_new_work_and_busy_rename_survives_detach() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            never_executed("asked"),
            response(&chat(None)),
            response(&chat(None)),
        ]);
        let cfg = config_at(tmp.path(), &format!("{}/chat/completions", peer.url));
        let launch = Launch::capture(&cfg).unwrap();
        let session = owner_at(tmp.path());
        session
            .attach("origin", Some("initial attachment".into()))
            .unwrap();
        session
            .attach("reader", Some("stale attachment".into()))
            .unwrap();
        let accepted = submit(&session, "origin", 1, "initial", Some(0), None, &launch).unwrap();
        let question = asked(&session, "reader");
        let base = saved(&session.path);
        assert_eq!(base.name.as_deref(), Some("initial attachment"));
        let now = renamed(&base, "renamed while busy");
        let before = log_len(&session.path);
        session
            .settle(Some(accepted.run), Some(&base), &now, None)
            .unwrap();
        assert_eq!(log_len(&session.path), before);
        assert!(!lock(&session.state).handle.as_ref().unwrap().stopped());
        session.detach("origin");
        assert!(session.answer(accepted.run, question.id, Approval::Deny));
        let update = finished(&session, "reader");
        assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
        assert_eq!(saved(&session.path), now);
        assert!(!lock(&session.state).settings_pending);
        let own = "the published cutoff is the log's own end";
        assert_eq!(update.log_end, Some(log_len(&session.path)), "{own}");
        assert!(count(&entries(&session.path), "settings") > 0);
        submit(&session, "reader", 2, "next", update.log_end, None, &launch).unwrap();
        finished(&session, "reader");
        assert_eq!(saved(&session.path).name, now.name);
        assert_eq!(peer.finish().len(), 3);
    }
    #[test]
    fn authority_maintenance_applies_deferred_settings_once_per_pass_round_robin() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let base = settings(Some("before".into()), cfg.name.clone());
        let now = renamed(&base, "after");
        let mut owners = Vec::new();
        let mut before = Vec::new();
        for index in 0..32 {
            let owner = registry
                .session(&tmp.path().join(format!("s-{index:02}")))
                .unwrap();
            let frame = lh_config::settings::frame(&cfg, &[]);
            log_at(&owner.path, sh_header(), frame)
                .append(Record::Settings(base.clone()))
                .unwrap();
            before.push(fs::read(owner.path.join(LOG)).unwrap());
            lock(&owner.state).busy = Some(index + 1);
            owner
                .settle(Some(index + 1), Some(&base), &now, None)
                .unwrap();
            // Finish every worker before maintenance: publication must not
            // bypass the settings budget or apply twice for its selected owner.
            finish_fixture(&owner, cancelled(None), true);
            owners.push(owner);
        }
        for (pass, selected) in owners.iter().enumerate() {
            registry.maintain();
            // The selected owner's resident thread writes; barrier on it.
            selected.resident_facts();
            for (index, owner) in owners.iter().enumerate() {
                assert_eq!(owner.busy(), None, "completion {index} was not reconciled");
                assert_eq!(lock(&owner.state).settings_pending, index > pass);
                let written = fs::read(owner.path.join(LOG)).unwrap() != before[index];
                assert_eq!(written, index <= pass, "pass {pass}, owner {index}");
            }
            assert_eq!(saved(&selected.path), now);
        }
        assert!(!registry.active());
    }
    #[test]
    fn idle_admission_does_not_write_deferred_settings_over_its_seen_boundary() {
        let tmp = tempdir();
        let peer = Peer::start(chats(2));
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let session = owner_at(tmp.path());
        session.attach("view", Some("before".into())).unwrap();
        let weak = Arc::downgrade(&session);
        *lock(&session.before_finish) = Some(Box::new(move || {
            let session = weak.upgrade().unwrap();
            let base = saved(&session.path);
            session
                .settle(session.busy(), Some(&base), &renamed(&base, "after"), None)
                .unwrap();
        }));
        let (published, observed) = std::sync::mpsc::channel();
        let weak = Arc::downgrade(&session);
        *lock(&session.after_finish_publish) = Some(Box::new(move || {
            let session = weak.upgrade().unwrap();
            // machine is still held, so this poll cannot persist settings.
            let update = poll(&session, "view", 0, 0).unwrap();
            assert!(update.busy.is_none());
            assert!(lock(&session.state).settings_pending);
            published.send(update).unwrap();
        }));
        let first = submit(&session, "view", 1, "first", Some(0), None, &launch).unwrap();
        let idle = observed.recv_timeout(HANG).unwrap();
        assert_eq!(idle.finished[0].run, first.run);
        assert_eq!(idle.finished[0].outcome, Some(Outcome::Completed));
        let second = submit(&session, "view", 2, "second", idle.log_end, None, &launch).unwrap();
        let ended = finished(&session, "view");
        assert_eq!(ended.finished.len(), 1, "status keeps the last run end");
        assert_eq!(ended.finished[0].run, second.run);
        let completed = |end: &Finished| end.recorded && end.outcome == Some(Outcome::Completed);
        assert!(ended.finished.iter().all(completed));
        assert!(ended.returned.is_empty());
        assert!(!lock(&session.state).settings_pending);
        assert_eq!(saved(&session.path).name.as_deref(), Some("after"));
        assert_eq!(peer.finish().len(), 2);
    }
    #[test]
    fn a_settings_change_that_fails_to_save_is_dropped_and_lets_the_runtime_exit() {
        let tmp = tempdir();
        let peer = Peer::start(chats(2));
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let session = owner_at(tmp.path());
        session.attach("view", Some("before".into())).unwrap();
        submit(&session, "view", 1, "first", Some(0), None, &launch).unwrap();
        finished(&session, "view");
        let base = saved(&session.path);
        // Make the log path unavailable without stealing a resident lock.
        // The failed operation cannot write a settings record into a directory.
        let hide = |path: &Path| {
            fs::rename(path.join(LOG), path.join("saved-log.jsonl")).unwrap();
            fs::create_dir(path.join(LOG)).unwrap();
        };
        let restore = |path: &Path| {
            fs::remove_dir(path.join(LOG)).unwrap();
            fs::rename(path.join("saved-log.jsonl"), path.join(LOG)).unwrap();
        };
        hide(&session.path);
        let idle = session.settle(None, Some(&base), &renamed(&base, "idle rename"), None);
        assert_eq!(refusal(idle), "IoError");
        assert!(!lock(&session.state).settings_pending);
        session.resident_facts();
        assert!(!session.retained(), "a failed save holds the runtime");
        restore(&session.path);
        // Deferred behind a run, then refused as the run ends: dropped too.
        let weak = Arc::downgrade(&session);
        let deferred = renamed(&base, "deferred rename");
        *lock(&session.before_finish) = Some(Box::new(move || {
            let session = weak.upgrade().unwrap();
            session
                .settle(session.busy(), Some(&base), &deferred, None)
                .unwrap();
            assert!(lock(&session.state).settings_pending);
        }));
        let weak = Arc::downgrade(&session);
        *lock(&session.after_finish_publish) = Some(Box::new(move || {
            // Make the deferred write fail at the same resource boundary.
            hide(&weak.upgrade().unwrap().path);
        }));
        submit(&session, "view", 2, "second", None, None, &launch).unwrap();
        let ended = finished(&session, "view");
        assert!(
            ended
                .finished
                .iter()
                .all(|end| end.outcome == Some(Outcome::Completed))
        );
        session.maintain();
        session.resident_facts();
        restore(&session.path);
        assert!(!lock(&session.state).settings_pending);
        assert!(
            !session.retained(),
            "a failed deferred save holds the runtime"
        );
        let name = saved(&session.path).name;
        assert!(!matches!(
            name.as_deref(),
            Some("idle rename" | "deferred rename")
        ));
        assert_eq!(diagnostic_names(&session), ["IoError", "IoError"]);
        assert_eq!(peer.finish().len(), 2);
    }
    #[test]
    fn a_follow_up_that_cannot_start_says_why_and_returns_its_prompt() {
        let tmp = tempdir();
        let peer = Peer::start(chats(1));
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let session = viewed(tmp.path());
        let weak = Arc::downgrade(&session);
        *lock(&session.before_finish) = Some(Box::new(move || {
            let session = weak.upgrade().unwrap();
            queue_at_boundary(&session, "view", 2, "queued");
            // The follow-up gets no run id.
            session.run_limit.store(true, Ordering::Relaxed);
        }));
        submit(&session, "view", 1, "first", Some(0), None, &launch).unwrap();
        let ended = finished(&session, "view");
        assert_eq!(ended.finished.len(), 1, "no follow-up ran");
        assert_eq!(texts_of(&ended), ["queued"]);
        let warnings = session.status("view", 0, 0, true).unwrap().warnings;
        let why = warnings
            .iter()
            .any(|(_, content)| content.starts_with("follow-up not started: "));
        assert!(why, "{warnings:?}");
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn pending_settings_merge_only_changed_fields_and_effort_preserves_the_frame() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let session = owner_at(tmp.path());
        views(&session, &["reader"]);
        let base = settings(Some("old".into()), cfg.name.clone());
        let mut frame = lh_config::settings::frame(&cfg, &[]);
        frame.instructions = "newest independently edited instructions\n".into();
        frame.max_tokens = Some(1234);
        log_at(&session.path, sh_header(), frame.clone())
            .append(Record::Settings(base.clone()))
            .unwrap();
        lock(&session.state).busy = Some(7); // deterministic deferred-settings boundary
        let unnamed = Settings {
            name: None,
            ..base.clone()
        };
        session
            .settle(Some(7), Some(&base), &unnamed, None)
            .unwrap();
        let other = Settings {
            profile: "other".into(),
            effort: Some(Effort::High),
            ..base.clone()
        };
        session
            .settle(Some(7), Some(&base), &other, Some(Effort::High))
            .unwrap();
        assert!(session.retained());
        assert_eq!(
            refusal(session.settle(Some(8), Some(&base), &base, None)),
            "RuntimeChanged"
        );
        finish_fixture(&session, cancelled(None), true);
        session.maintain();
        session.resident_facts(); // the resident writes; barrier on it
        let history = folded(&session.path);
        let merged = Settings {
            name: None,
            ..other
        };
        assert_eq!(history.settings, Some(merged));
        frame.effort = Some(Effort::High);
        assert_eq!(history.frame, Some(frame));
        let records = entries(&session.path);
        let edits: Vec<_> = records.iter().rev().take(2).rev().collect();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0]["type"], json!("settings"));
        assert_eq!(edits[1]["type"], json!("frame"));
        let end = log_len(&session.path);
        assert_eq!(poll(&session, "reader", 0, 0).unwrap().log_end, Some(end));
        session.resident_facts();
        assert!(!session.retained());
    }
    #[test]
    fn pre_first_turn_name_overrides_attachment_without_creating_an_empty_log() {
        let tmp = tempdir();
        let peer = Peer::start(chats(1));
        let cfg = config_at(tmp.path(), &format!("{}/chat/completions", peer.url));
        let session = owner_at(tmp.path());
        session
            .attach("origin", Some("stale attachment".into()))
            .unwrap();
        session
            .settle(None, None, &settings(None, cfg.name.clone()), None)
            .unwrap();
        assert!(!session.path.exists());
        session.resident_facts();
        assert!(!session.retained());
        let launch = Launch::capture(&cfg).unwrap();
        submit(&session, "origin", 1, "initial", Some(0), None, &launch).unwrap();
        finished(&session, "origin");
        assert_eq!(saved(&session.path).name, None);
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn runtime_interrupt_returns_leftovers_and_never_starts_a_completed_followup() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        views(&session, &["client-1"]);
        let old_servers = Arc::downgrade(lock(&session.machine).servers.as_ref().unwrap());
        {
            let _machine = lock(&session.machine);
            let mut state = lock(&session.state);
            state.busy = Some(7);
            state.pending.push_back(prompt(1, "late\ncomplete prompt"));
        }
        session.interrupt();
        finish_fixture(&session, completed(Some(0)), true);
        // Interrupt returns the queued input instead of starting a follow-up.
        session.shutdown();
        session.reaper.drain();
        let ended = "MCP ownership must end even while this view holds the Session";
        assert!(old_servers.upgrade().is_none(), "{ended}");
        let update = poll(&session, "client-1", 0, 0).unwrap();
        assert_eq!(update.busy, None);
        assert_eq!(update.finished.len(), 1);
        assert_eq!(
            update.finished[0].error.as_deref(),
            Some("RuntimeInterrupted")
        );
        assert_eq!(update.finished[0].outcome, None);
        assert_eq!(update.returned[0].text, "late\ncomplete prompt");
        assert_eq!(refusal(session.attach("late", None)), "RuntimeStopping");
    }
    #[test]
    fn recorded_input_retires_only_its_exact_admission_even_with_duplicate_text() {
        let tmp = tempdir();
        fs::write(tmp.path().join(LOG), b"record\n").unwrap();
        let end = log_len(tmp.path());
        let mut state = State {
            launch: Some(prompt(1, "same").id()),
            pending: VecDeque::from([prompt(1, "same"), prompt(2, "same"), prompt(3, "later")]),
            ..State::default()
        };
        let mut compact = Message::text(Role::Assistant, "same".into());
        compact.prompt = Some(lh_core::conversation::Prompt::Checkpoint);
        deliver(&mut state, None, compact, end);
        let admitted = "compaction's same-text prompt was not the admitted input";
        assert!(state.initial().is_some(), "{admitted}");
        for (id, remaining) in [(1, 2), (2, 1)] {
            deliver(
                &mut state,
                Some(&prompt(id, "unused").id()),
                user("same"),
                end,
            );
            assert_eq!(state.waiting().count(), remaining);
        }
        assert_eq!(state.waiting().next().unwrap().receipt.id, 3);
    }
    #[test]
    fn parent_prompt_count_cutoff_is_exact_and_never_moves_to_queued_input() {
        let tmp = tempdir();
        let mut initial = prompt(1, "same text");
        initial.parent = true;
        let mut state = State {
            launch: Some(initial.id()),
            pending: VecDeque::from([initial, prompt(2, "same text")]),
            child: Some(ChildProgress::new(1)),
            ..State::default()
        };
        let mut log = Vec::new();
        let mut append = |line: &[u8]| {
            log.extend_from_slice(line);
            fs::write(tmp.path().join(LOG), &log).unwrap();
            log.len() as u64
        };
        let mut resume = Message::text(Role::Assistant, "same text".into());
        resume.prompt = Some(lh_core::conversation::Prompt::Checkpoint);
        deliver(&mut state, None, resume, append(b"resume record\n"));
        assert_eq!(state.child.as_ref().unwrap().delivered, None);
        let cutoff = append(b"parent prompt record\n");
        deliver(
            &mut state,
            Some(&prompt(1, "unused").id()),
            user("same text"),
            cutoff,
        );
        assert_eq!(state.child.as_ref().unwrap().delivered, Some(cutoff));
        assert_eq!(state.waiting().count(), 1);
        let end = append(b"queued input record\n");
        deliver(
            &mut state,
            Some(&prompt(2, "unused").id()),
            user("same text"),
            end,
        );
        assert!(state.waiting().next().is_none());
        assert_eq!(state.child.as_ref().unwrap().delivered, Some(cutoff));
    }
    #[test]
    fn worker_unwind_reports_one_failure_and_notifies_its_linked_parent_once() {
        let tmp = tempdir();
        let peer = Peer::start(vec![never_executed("unwind")]);
        let cfg = config_at(tmp.path(), &peer.url);
        let session = viewed(tmp.path());
        let work = session.fixture_child();
        let link = link("child", flag());
        let (notify, notified) = std::sync::mpsc::channel();
        pin(&session, work.1, &link, move || notify.send(()).unwrap());
        {
            let mut state = lock(&session.state);
            state.link = Some(link);
            state.pinned = true;
        }
        let run = panicking_run(&session);
        run_worker(&session, cfg, "not inferred", run);
        let failed = poll(&session, "view", 0, 0).unwrap();
        assert_eq!(failed.finished.len(), 1);
        assert_eq!(
            failed.finished[0].error.as_deref(),
            Some("RuntimeEngineFailed")
        );
        assert!(!failed.finished[0].recorded);
        assert!(
            failed.finished[0].done.is_none(),
            "an unwind must not reuse a prior run's Done"
        );
        assert_eq!(peer.finish().len(), 1);
        let error = work.0.child_outcome(work.1).unwrap().unwrap_err();
        assert_eq!(error.name(), "ChildFailed");
        let reason = |fact: &lh_core::error::Fact| matches!(fact, lh_core::error::Fact::Reason(reason) if reason == "RuntimeEngineFailed");
        assert!(error.facts().iter().any(reason));
        assert_eq!(notified.try_recv(), Ok(()));
        unanswered(&notified);
    }
    #[test]
    fn late_followup_uses_the_same_worker_original_launch_and_fresh_control_target() {
        let tmp = tempdir();
        let peer = Peer::start(chats(2));
        let mut cfg = config_at(tmp.path(), &peer.url);
        let original = vec![("LH_SAVED_WORKER".into(), "original".into())];
        cfg.variables = Arc::new(Variables::new(original));
        let launch = Launch::capture(&cfg).unwrap();
        let session = owner_at(tmp.path());
        session.attach("view", Some("before".into())).unwrap();
        let servers = lock(&session.machine).servers.as_ref().unwrap().clone();
        let expected_variables = launch.load().unwrap().variables;
        let path = cfg.path.clone();
        let (threads, observed) = std::sync::mpsc::channel();
        before_finish(&session, move |session| {
            threads.send(thread::current().id()).unwrap();
            let variables = lock(&session.machine).variables.as_ref().unwrap().clone();
            assert!(*variables == *expected_variables);
            // The engine retains the writer across this accepted-work
            // interval, but admission/status never wait on its lock.
            assert_eq!(
                refusal(session::Session::existing(&session.path)),
                "SessionBusy"
            );
            let (old, stale) = {
                let state = lock(&session.state);
                (state.busy.unwrap(), state.handle.as_ref().unwrap().clone())
            };
            queue_at_boundary(&session, "view", 2, "late complete input");
            let base = saved(&session.path);
            session
                .settle(Some(old), Some(&base), &renamed(&base, "after"), None)
                .unwrap();
            // Reopening the config would fail: the accepted follow-up must
            // keep its resolved launch, not the next submitter’s settings.
            fs::write(&path, b"not valid configuration").unwrap();
            let (threads, servers) = (threads.clone(), servers.clone());
            before_finish(&session, move |session| {
                threads.send(thread::current().id()).unwrap();
                let current = lock(&session.state).busy.unwrap();
                assert_ne!(current, old);
                assert!(session.stop(old) != Stop::Stopped);
                assert!(!session.answer(old, 0, Approval::AllowOnce));
                stale.stop();
                assert!(!lock(&session.state).handle.as_ref().unwrap().stopped());
                assert!(lock(&session.state).settings_pending);
                let machine = lock(&session.machine);
                assert!(Arc::ptr_eq(machine.servers.as_ref().unwrap(), &servers));
                assert!(Arc::ptr_eq(machine.variables.as_ref().unwrap(), &variables));
            });
        });
        let receipt = submit(&session, "view", 1, "first input", Some(0), None, &launch).unwrap();
        let ended = finished(&session, "view");
        let first = observed.recv_timeout(HANG).unwrap();
        let same = "accepted follow-ups must not start another worker";
        assert_eq!(observed.recv_timeout(HANG).unwrap(), first, "{same}");
        assert_eq!(ended.finished.len(), 1, "status keeps the last run end");
        assert!(ended.finished[0].run > receipt.run);
        let completed = |end: &Finished| end.outcome == Some(Outcome::Completed) && end.recorded;
        assert!(ended.finished.iter().all(completed));
        assert!(ended.pending.is_empty());
        assert!(ended.returned.is_empty());
        assert!(!lock(&session.state).settings_pending);
        assert_eq!(
            refusal(session::Session::existing(&session.path)),
            "SessionBusy"
        );
        assert_eq!(saved(&session.path).name.as_deref(), Some("after"));
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        assert_eq!(lh_testkit::body(&requests[1])["model"], "synthetic");
        assert!(asked_with(&requests[1], "late complete input"));
    }
    #[test]
    fn a_done_the_log_cannot_keep_starts_no_followup_and_shows_its_token() {
        let tmp = tempdir();
        let peer = Peer::start(chats(1));
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let session = viewed(tmp.path());
        lh_host::session::fault::plant(&session.path, "done");
        before_finish(&session, |session| {
            queue_at_boundary(&session, "view", 2, "queued input")
        });
        let receipt = submit(&session, "view", 1, "first input", Some(0), None, &launch).unwrap();
        let ended = finished(&session, "view");
        assert_eq!(ended.finished.len(), 1, "no follow-up builds on it");
        assert_eq!(ended.finished[0].run, receipt.run);
        assert_eq!(ended.finished[0].outcome, Some(Outcome::Completed));
        assert!(!ended.finished[0].recorded);
        assert_eq!(texts_of(&ended), ["queued input"]);
        let status = st(&session, "view");
        assert!(status.log_failed);
        assert_eq!(diagnostic_names(&session), ["IoError"]);
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn prompt_admitted_after_last_deliver_starts_a_subsequent_normal_turn() {
        let tmp = tempdir();
        let peer = Peer::start(chats(1));
        let cfg = config_at(tmp.path(), &format!("{}/chat/completions", peer.url));
        let session = owner_at(tmp.path());
        views(&session, &["reader"]);
        let initial_run = next_run().unwrap();
        // Precisely the state at the last-deliver/Finished boundary, without
        // timing sleeps or a second engine: the follow-up uses the real session worker.
        busy_at(
            &session,
            initial_run,
            Some(cfg),
            [prompt(7, "late\ncomplete prompt")],
        );
        finish_fixture(&session, completed(Some(0)), true);
        session.maintain();
        let update = spin("follow-up turn did not finish", || {
            Some(poll(&session, "reader", 0, 0).unwrap()).filter(|update| update.busy.is_none())
        });
        assert!(update.returned.is_empty());
        assert_eq!(update.finished.len(), 1);
        assert!(update.finished[0].run > initial_run);
        assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
        assert!(asked_with(&peer.finish()[0], "late\ncomplete prompt"));
    }
    #[test]
    fn scripted_completion_stays_fenced_while_noninteractive_view_followup_is_running() {
        let tmp = tempdir();
        let (peer, arrival, release) = held_peer(vec![never_executed("followup-scripted")], 0);
        let cfg = config_at(tmp.path(), &peer.url);
        let session = owner_at(tmp.path());
        views(&session, &["script", "view"]);
        let own_done = Record::done(&Ok(Outcome::Completed), 0);
        let mut writer = log_at(
            &session.path,
            sh_header(),
            lh_config::settings::frame(&cfg, &[]),
        );
        writer
            .append(Record::Started {
                inputs: Vec::new(),
                at_ms: 0,
            })
            .unwrap();
        writer
            .append(Record::Message {
                input: None,
                message: user("own input"),
            })
            .unwrap();
        writer.append(own_done.clone()).unwrap();
        let before = writer.bytes();
        drop(writer);
        let own_run = next_run().unwrap();
        // Model the exact post-last-delivery boundary. The follow-up engine
        // is real and held at its request, not a sleep or guessed schedule.
        let mut late = prompt(7, "late view input");
        late.receipt.client = "view".into();
        busy_at(&session, own_run, Some(cfg), [late]);
        {
            let mut state = lock(&session.state);
            state.log_end = Some(before);
            state
                .event(Event::Record(own_done), log_len(&session.path))
                .unwrap();
        }
        finish_fixture(&session, completed(Some(before)), false);
        session.maintain();
        arrival.recv_timeout(HANG).unwrap();
        let update = poll(&session, "script", 0, 0).unwrap();
        let followup = update.busy.expect("accepted follow-up is still running");
        assert_ne!(followup, own_run);
        assert_eq!(update.finished.len(), 1);
        assert_eq!(update.finished[0].run, own_run);
        assert!(update.finished[0].recorded);
        assert!(update.finished[0].done.is_none());
        assert!(update.log_end.unwrap() > before);
        assert!(update.questions.is_empty());
        let own = interval(&session, own_run, 0, before);
        assert!(
            own.iter()
                .any(|(_, record)| matches!(record, Record::Done { .. }))
        );
        assert!(!said(&own, "late view input"));
        release.send(()).unwrap();
        let ended = spin("noninteractive follow-up did not finish", || {
            let ended = poll(&session, "script", 0, 0).unwrap();
            assert!(
                ended.questions.is_empty(),
                "queued view input must not enable approvals"
            );
            Some(ended).filter(|ended| ended.busy.is_none())
        });
        assert_eq!(ended.finished.len(), 1);
        assert_eq!(ended.finished[0].run, followup);
        assert_eq!(ended.finished[0].outcome, Some(Outcome::ApprovalRequired));
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn accepted_followup_keeps_running_settings_then_saves_deferred_edits() {
        let tmp = tempdir();
        let peer = Peer::start(chats(1));
        let mut cfg = config_at(tmp.path(), &format!("{}/chat/completions", peer.url));
        // An effective override updates both saved settings and the profile
        // from which the accepted request frame is built.
        cfg.set_effort(Effort::Low).unwrap();
        let session = owner_at(tmp.path());
        views(&session, &["reader"]);
        let base = Settings {
            effort: cfg.effort,
            ..settings(Some("old".into()), cfg.name.clone())
        };
        let mut writer = log_at(
            &session.path,
            sh_header(),
            lh_config::settings::frame(&cfg, &[]),
        );
        writer.append(Record::Settings(base.clone())).unwrap();
        let before = writer.bytes();
        drop(writer);
        let run = next_run().unwrap();
        busy_at(
            &session,
            run,
            Some(cfg),
            [prompt(1, "late\ncomplete prompt")],
        );
        lock(&session.state).log_end = Some(before);
        let now = Settings {
            effort: Some(Effort::High),
            ..settings(Some("new".into()), "other".into())
        };
        session
            .settle(Some(run), Some(&base), &now, Some(Effort::High))
            .unwrap();
        finish_fixture(&session, completed(Some(before)), true);
        session.maintain();
        let update = finished(&session, "reader");
        assert_eq!(update.finished.len(), 1);
        assert_eq!(
            update.finished[0].error,
            None,
            "deferred settings must not invalidate already accepted work: {:?}",
            update.finished[0].diagnostic.as_ref().map(|d| &d.report)
        );
        assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
        assert!(update.returned.is_empty());
        let history = folded(&session.path);
        assert_eq!(history.settings, Some(now));
        assert_eq!(history.frame.unwrap().effort, Some(Effort::High));
        let requests = peer.finish();
        assert_eq!(requests.len(), 1);
        let effort = &lh_testkit::body(&requests[0])["reasoning_effort"];
        assert_eq!(effort, "low", "accepted work must keep its original effort");
    }
    #[test]
    fn buffered_input_can_force_a_held_approval_and_stop_revokes_the_followup() {
        for stop in [false, true] {
            let tmp = tempdir();
            let held = json!([lh_testkit::call(0, "held", "printf must-not-execute")]);
            let mut replies = vec![response(&chat(Some(held))), response(&chat(None))];
            replies.truncate(if stop { 1 } else { 2 });
            let (peer, request, release) = held_peer(replies, 0);
            let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
            let session = viewed(tmp.path());
            let first = submit(&session, "view", 1, "original", Some(0), None, &launch).unwrap();
            request.recv_timeout(HANG).unwrap();
            let text = "pending identity";
            let pending =
                submit(&session, "view", 2, text, None, Some(first.run), &launch).unwrap();
            let same_text =
                submit(&session, "view", 3, text, None, Some(first.run), &launch).unwrap();
            release.send(()).unwrap();
            spin("held approval never appeared", || {
                let status = session.status("view", 0, 0, true).unwrap();
                (!status.questions.is_empty()).then_some(())
            });
            let delivered = |path: &Path| {
                let history = folded(path);
                let users = history.messages.iter();
                users
                    .filter(|m| m.role == Role::User && m.content.as_deref() == Some(text))
                    .count()
            };
            assert_eq!(delivered(&session.path), 0);
            if stop {
                let owner = Arc::downgrade(&session);
                *lock(&session.before_finish) = Some(Box::new(move || {
                    assert_eq!(owner.upgrade().unwrap().stop(first.run), Stop::Stopped);
                }));
            }
            assert!(
                session.send_now(first.run),
                "buffering at Step must not claim insertion"
            );
            let ended = finished(&session, "view");
            assert_eq!(delivered(&session.path), if stop { 0 } else { 2 });
            if stop {
                for receipt in [&pending.receipt, &same_text.receipt] {
                    assert!(
                        ended
                            .returned
                            .iter()
                            .any(|r| Some(&r.receipt) == receipt.as_ref())
                    );
                }
            } else {
                let records = entries(&session.path);
                let done = records.iter().position(|r| r["type"] == "done").unwrap();
                let inserted = |r: &serde_json::Value| {
                    r["type"] == "message" && r["message"]["content"] == text
                };
                let inserted = records.iter().position(inserted).unwrap();
                assert!(
                    done < inserted,
                    "durable cancelled Done precedes forced delivery"
                );
                assert!(ended.returned.is_empty());
            }
            assert_eq!(peer.finish().len(), if stop { 1 } else { 2 });
        }
    }

    #[test]
    fn a_pending_approval_keeps_warming_inactive() {
        let tmp = tempdir();
        let (peer, arrival, release) =
            held_peer(vec![never_executed("asked"), response(&chat(None))], 1);
        let cfg = config_at(tmp.path(), &format!("{}/chat/completions", peer.url));
        let launch = Launch::capture(&cfg).unwrap();
        let session = viewed(tmp.path());
        let accepted = submit(&session, "view", 1, "ask", Some(0), None, &launch).unwrap();
        let asked = asked(&session, "view");
        // The owner's tick sees a busy run, yet keeps the paused lane parked.
        tick(&session);
        assert!(
            !session.warming.active(),
            "no refresh while a user is being asked"
        );
        assert!(session.answer(accepted.run, asked.id, Approval::Deny));
        arrival.recv_timeout(HANG).unwrap();
        tick(&session);
        assert!(
            session.warming.active(),
            "the active run resumes after the user boundary"
        );
        release.send(()).unwrap();
        let update = finished(&session, "view");
        assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn a_view_that_never_polled_learns_the_pending_approval_from_status() {
        let tmp = tempdir();
        let peer = Peer::start(vec![never_executed("asked"), response(&chat(None))]);
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let session = owner_at(tmp.path());
        views(&session, &["origin"]);
        let text = "ask before executing";
        let accepted = submit(&session, "origin", 1, text, Some(0), None, &launch).unwrap();
        let asked = asked(&session, "origin");
        // An unanswered approval survives losing every view.
        session.detach("origin");
        session.maintain();
        assert!(!session.attached());
        assert_eq!(session.busy(), Some(accepted.run));
        assert!(session.accepting(accepted.run));
        assert_eq!(session.questions()[0].id, asked.id);
        views(&session, &["late"]);
        // No cursor, no replay: the view that joined last asks once.
        let status = session.status("late", 0, 0, true).unwrap();
        assert_eq!(status.incarnation, session.incarnation);
        assert_eq!(status.busy, Some(accepted.run));
        assert_eq!(status.questions.len(), 1);
        assert_eq!(status.questions[0].id, asked.id);
        assert_eq!(status.questions[0].call, "printf never-executed");
        assert!(
            status.queued.is_empty(),
            "nothing waits behind the approval"
        );
        let update = poll(&session, "late", 0, 0).unwrap();
        assert_eq!(status.seen, update.log_end);
        assert_eq!(update.questions.len(), 1);
        assert_eq!(update.questions[0].id, asked.id);
        assert!(session.answer(asked.run, asked.id, Approval::Deny));
        let update = finished(&session, "late");
        assert!(update.questions.is_empty());
        assert_eq!(lock(&session.state).question_bytes, 0);
        assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn warning_ids_and_cursors_survive_owner_eviction_in_the_same_authority() {
        let tmp = tempdir();
        let path = tmp.path().join("session");
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let open = |path: &Path| {
            let owner = registry.session(path).unwrap();
            owner.attach("view", None).unwrap();
            lock(&owner.state).log_end = Some(0);
            owner
        };
        let owner = open(&path);
        lock(&owner.state).warn("before eviction".into()).unwrap();
        let status = st(&owner, "view");
        let (seen, incarnation) = (status.warnings[0].0, status.incarnation);
        let retired = Arc::downgrade(&owner);
        owner.detach("view");
        drop(owner);
        registry.maintain();
        assert!(retired.upgrade().is_none());

        let owner = open(&path);
        let empty = owner.status("view", 0, seen, false).unwrap();
        assert_eq!(empty.incarnation, incarnation);
        assert!(
            empty.warnings.is_empty(),
            "a recreated empty owner accepts the old cursor"
        );
        for _ in 0..=REPLAY_COUNT {
            lock(&owner.state).warn("after eviction".into()).unwrap();
        }
        owner.signal.bump();
        let next = owner.status("view", 0, seen, false).unwrap();
        assert_eq!(next.warnings.len(), REPLAY_COUNT);
        assert!(next.warnings.iter().all(|(id, _)| *id > seen));
        assert!(next.warnings.windows(2).all(|pair| pair[0].0 < pair[1].0));
        let seen = next.warnings.last().unwrap().0;
        assert!(
            owner
                .status("view", 0, seen, false)
                .unwrap()
                .warnings
                .is_empty()
        );

        let other = open(&tmp.path().join("other"));
        assert!(
            other
                .status("view", 0, seen, false)
                .unwrap()
                .warnings
                .is_empty()
        );
        assert_eq!(
            refusal(other.status("view", 0, u64::MAX, false)),
            "RuntimeCursor"
        );
        assert!(!path.join(LOG).exists());
    }

    #[test]
    fn a_warning_lives_in_memory_and_a_view_that_joins_after_it_still_reads_it() {
        let tmp = tempdir();
        let session = owner_at(tmp.path());
        views(&session, &["origin"]);
        // No file may hold a warning: it can echo the provider's words.
        lock(&session.state)
            .warn("provider: synthetic".into())
            .unwrap();
        views(&session, &["late"]);
        let status = session.status("late", 0, 0, true).unwrap();
        assert_eq!(status.warnings.len(), 1);
        assert_eq!(status.warnings[0].1, "provider: synthetic");
        let seen = status.warnings[0].0;
        let again = session.status("late", 0, seen, true).unwrap();
        assert!(again.warnings.is_empty(), "a warning is read once");
    }

    #[test]
    fn question_budget_failure_finishes_the_owner_without_permission() {
        let tmp = tempdir();
        let peer = Peer::start(vec![never_executed("asked")]);
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let session = owner_at(tmp.path());
        let budget = Arc::new(QuestionBudget::default());
        let full = budget.reserve(QUESTION_BYTES).unwrap();
        lock(&session.state).budget = Some(budget.clone());
        views(&session, &["view"]);
        let text = "must refuse the question";
        let accepted = submit(&session, "view", 1, text, Some(0), None, &launch).unwrap();
        let update = finished(&session, "view");
        assert!(update.questions.is_empty());
        assert_eq!(lock(&session.state).question_bytes, 0);
        assert_eq!(update.finished.len(), 1);
        assert_eq!(
            update.finished[0].error.as_deref(),
            Some("RuntimeQuestionLimit")
        );
        assert_eq!(update.finished[0].run, accepted.run);
        let cancelled =
            |r: &serde_json::Value| r["type"] == "policy" && r["approval"] == "cancelled";
        assert!(entries(&session.path).iter().any(cancelled));
        drop(full);
        assert!(budget.reserve(QUESTION_BYTES).is_ok());
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn one_question_entry_owns_its_reply_and_competing_stale_or_stopped_answers() {
        let tmp = tempdir();
        let owner = owner_at(tmp.path());
        let old = owner.target(10, Some(0));
        let current = owner.target(11, Some(0));
        let ask = |id| {
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            let mut state = lock(&owner.state);
            assert!(state.questions.is_empty());
            assert_eq!(state.question_bytes, 0);
            state.question(question_of(id, 11, "call")).unwrap();
            state.questions.get_mut(&id).unwrap().reply = Some(send);
            receive
        };
        let receive = ask(100);
        assert!(!old.handle.answer(100, Approval::AllowOnce));
        let start = Arc::new(std::sync::Barrier::new(3));
        let threads: Vec<_> = [Approval::AllowOnce, Approval::Deny]
            .map(|answer| {
                let (handle, start) = (current.handle.clone(), start.clone());
                thread::spawn(move || {
                    start.wait();
                    handle.answer(100, answer)
                })
            })
            .into();
        start.wait();
        let accepted = threads
            .into_iter()
            .map(|t| t.join().unwrap())
            .filter(|accepted| *accepted);
        assert_eq!(accepted.count(), 1);
        let answer = receive.recv_timeout(HANG).unwrap().unwrap();
        assert!(matches!(answer, Approval::AllowOnce | Approval::Deny));
        assert!(!current.handle.answer(100, Approval::AllowOnce));
        let receive = ask(101);
        current.handle.stop();
        assert_eq!(refused_by(&receive), Error::CANCELLED);
        assert!(!current.handle.answer(101, Approval::AllowOnce));
        let state = lock(&owner.state);
        assert!(state.questions.is_empty());
        assert_eq!(state.question_bytes, 0);
    }
    fn question_of(id: u64, run: u64, call: &str) -> Question {
        Question {
            id,
            run,
            tool_call_id: call.into(),
            call: "raw call".into(),
            details: "details".into(),
            child: None,
            why: "why".into(),
        }
    }

    #[test]
    fn pending_approval_count_and_bytes_refuse_without_evicting_or_answering() {
        let mut state = State::default();
        let question = |id| question_of(id, 1, &format!("call-{id}"));
        for id in 1..=QUESTIONS as u64 {
            state.question(question(id)).unwrap();
        }
        let bytes = state.question_bytes;
        assert_eq!(
            refusal(state.question(question(1000))),
            "RuntimeQuestionLimit"
        );
        assert_eq!(state.questions.len(), QUESTIONS);
        assert_eq!(state.question_bytes, bytes);
        for id in 1..=QUESTIONS as u64 {
            assert_eq!(
                state.questions[&id].question.tool_call_id,
                format!("call-{id}")
            );
        }
        let mut state = State::default();
        let mut huge = question(1);
        huge.call = "x".repeat(QUESTION_BYTES);
        assert_eq!(refusal(state.question(huge)), "RuntimeQuestionLimit");
        assert!(state.questions.is_empty());
        assert_eq!(state.question_bytes, 0);
    }
    #[test]
    fn durable_admission_pumps_headers_and_partial_lines_and_deduplicates_before_guards() {
        use std::{io::Write, sync::mpsc::channel};
        for partial in [false, true] {
            let tmp = tempdir();
            let (arrived, request) = channel();
            let (release, wait) = channel();
            let peer = Peer::serve(2, move |n, stream| {
                let reply = response(&chat(None));
                if n == 0 {
                    let split = match partial {
                        true => reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 11,
                        false => 0,
                    };
                    stream.write_all(&reply[..split]).unwrap();
                    stream.flush().unwrap();
                    arrived.send(()).unwrap();
                    wait.recv_timeout(HANG).unwrap();
                    let _ = stream.write_all(&reply[split..]);
                } else {
                    let _ = stream.write_all(&reply);
                }
            });
            let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
            let owner = viewed(tmp.path());
            views(&owner, &["replacement"]);
            let first = submit(&owner, "view", 1, "first", Some(0), None, &launch).unwrap();
            let first_input = first.prompt_receipt().unwrap().input;
            assert!(first_input > 0);
            request.recv_timeout(HANG).unwrap();
            let key = key("1111111111111111", 1);
            let private = "PRIVATE-PENDING";
            let admit = prompt_admit(private, None, Some(first.run));
            let second = owner
                .admit_key("view", key.clone(), admit, &launch)
                .unwrap();
            let receipt = second.prompt_receipt().unwrap().clone();
            assert!(receipt.input > first_input);
            let before_retry = fs::read(owner.path.join(LOG)).unwrap();
            let retry = prompt_admit(private, None, None);
            let retried = owner
                .admit_key("replacement", key.clone(), retry, &launch)
                .unwrap();
            assert_eq!(retried.receipt, second.receipt);
            assert_eq!(fs::read(owner.path.join(LOG)).unwrap(), before_retry);
            let changed = owner.admit_key(
                "replacement",
                key,
                prompt_admit("changed", None, None),
                &launch,
            );
            assert_eq!(refusal(changed), "InputChanged");
            let history = folded(&owner.path);
            assert_eq!(
                history.inputs.get(receipt.input).unwrap().text.as_ref(),
                private
            );
            assert!(
                !history
                    .messages
                    .iter()
                    .any(|m| m.content.as_deref() == Some(private))
            );
            let status = st(&owner, "replacement");
            assert_eq!(status.busy, Some(first.run));
            assert!(!serde_json::to_string(&status).unwrap().contains(private));
            assert_eq!(status.queued, [receipt]);
            release.send(()).unwrap();
            let outcome = finished(&owner, "view").finished.last().unwrap().outcome;
            assert_eq!(outcome, Some(Outcome::Completed));
            assert_eq!(peer.finish().len(), 2);
            assert!(folded(&owner.path).inputs.pending().next().is_none());
        }
    }

    #[test]
    fn a_stalled_busy_acceptance_has_no_receipt_or_queue_and_does_not_hold_status() {
        let tmp = tempdir();
        let (peer, request, release_provider) = held_peer(chats(2), 0);
        let launch = Launch::capture(&config_at(tmp.path(), &peer.url)).unwrap();
        let owner = viewed(tmp.path());
        let first = submit(&owner, "view", 1, "first", Some(0), None, &launch).unwrap();
        request.recv_timeout(HANG).unwrap();
        let (syncing, release_sync) = session::fault::stall(&owner.path, "accepted");
        let submitted = owner.clone();
        let (receive, worker) = sent(move || {
            submit(
                &submitted,
                "view",
                2,
                "second",
                None,
                Some(first.run),
                &launch,
            )
        });
        syncing.recv_timeout(HANG).unwrap();
        unanswered(&receive);
        let started = Instant::now();
        let status = st(&owner, "view");
        assert!(started.elapsed() < HANG);
        assert_eq!(status.busy, Some(first.run));
        assert!(status.queued.is_empty());
        assert!(
            !owner.send_now(first.run),
            "uncommitted input is not forceable work"
        );
        release_sync.send(()).unwrap();
        let receipt = receive.recv_timeout(HANG).unwrap().unwrap();
        assert!(receipt.prompt_receipt().unwrap().input > first.prompt_receipt().unwrap().input);
        lh_testkit::joined(worker);
        release_provider.send(()).unwrap();
        finished(&owner, "view");
        assert_eq!(peer.finish().len(), 2);
    }
    #[test]
    fn resident_engine_reads_one_prefix_and_keeps_all_appends_on_its_thread() {
        let tmp = tempdir();
        let peer = Peer::start(chats(2));
        let cfg = config_at(tmp.path(), &peer.url);
        let path = tmp.path().join("session");
        drop(started_log(&path, &cfg));
        let prefix = log_len(&path);
        let owner = opened(path, tmp.path());
        views(&owner, &["view"]);
        let launch = Launch::capture(&cfg).unwrap();
        let mut thread = None;
        let mut seen = Some(prefix);
        for id in 1..=2 {
            submit(
                &owner,
                "view",
                id,
                &format!("run {id}"),
                seen,
                None,
                &launch,
            )
            .unwrap();
            let ended = finished(&owner, "view");
            assert_eq!(
                ended.finished.last().unwrap().outcome,
                Some(Outcome::Completed)
            );
            let facts = owner.resident_facts();
            assert!(facts.writer);
            assert_eq!(
                facts.loaded_bytes, prefix,
                "a later run must not replay the log"
            );
            assert_eq!(facts.writing_thread, Some(facts.thread));
            assert!(
                !facts.writer_changed,
                "journal operations crossed session threads"
            );
            assert_ne!(facts.thread, std::thread::current().id());
            if let Some(first) = thread {
                assert_eq!(facts.thread, first);
            }
            thread = Some(facts.thread);
            let settings = settings(Some(format!("resident {id}")), cfg.name.clone());
            owner.settle(None, None, &settings, None).unwrap();
            let facts = owner.resident_facts();
            assert_eq!(facts.thread, thread.unwrap());
            assert_eq!(facts.writing_thread, thread);
            assert!(!facts.writer_changed);
            assert_eq!(facts.loaded_bytes, prefix);
            seen = Some(log_len(&owner.path));
        }
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn reopened_pending_input_is_offered_without_replay_and_ack_retires_only_after_sync() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/model");
        let path = tmp.path().join("session");
        let accepted =
            [(1, "PRIVATE-UNPROCESSED"), (2, "PRIVATE-MAY-HAVE-SPENT")].map(|(input, text)| {
                let mut record = accepted(input, text);
                if let Record::Accepted { client, id, .. } = &mut record {
                    (*client, *id) = (format!("{input:016x}"), 1);
                }
                record
            });
        cancelled_log(&path, &cfg, accepted.into(), vec![2]);
        let before = fs::read(path.join(LOG)).unwrap();
        let owner = opened(path.clone(), tmp.path());
        views(&owner, &["view"]);
        assert!(st(&owner, "view").returned.is_empty());
        let recovery = owner.status("view", 0, 0, true).unwrap();
        assert!(recovery.busy.is_none());
        let fenced: Vec<_> = recovery.returned.iter().map(|r| r.fenced).collect();
        assert_eq!(fenced, [false, true]);
        assert_eq!(
            fs::read(path.join(LOG)).unwrap(),
            before,
            "recovery is not replay"
        );
        let through = recovery.returned.last().unwrap().sequence;
        let (began, release) = session::fault::stall(&path, "acked");
        let acknowledging = owner.clone();
        let (receive, worker) = sent(move || acknowledging.acknowledge("view", through));
        began.recv_timeout(HANG).unwrap();
        unanswered(&receive);
        let status = st(&owner, "view");
        let unsynced = "readable Acked bytes are not a synced acknowledgment";
        assert_eq!(status.returned.len(), 2, "{unsynced}");
        assert!(status.busy.is_none());
        release.send(()).unwrap();
        receive.recv_timeout(HANG).unwrap().unwrap();
        lh_testkit::joined(worker);
        owner.acknowledge("view", through).unwrap();
        assert!(
            owner
                .status("view", through, 0, true)
                .unwrap()
                .returned
                .is_empty()
        );
        let records = entries(&path);
        let acks: Vec<_> = records.iter().filter(|r| r["type"] == "acked").collect();
        assert_eq!(acks.len(), 1);
        assert_eq!(acks[0]["inputs"], json!([1, 2]));
        let after = fs::read(path.join(LOG)).unwrap();
        owner.detach("view");
        drop(owner);
        let reopened = opened(path.clone(), tmp.path());
        views(&reopened, &["replacement"]);
        assert!(offered(&reopened, "replacement").is_empty());
        let admit = order(
            Task::Prompt("PRIVATE-UNPROCESSED".into()),
            Some(0),
            None,
            true,
        );
        let key = key("0000000000000001", 1);
        let stale = reopened.admit_key("replacement", key, admit, &Launch::capture(&cfg).unwrap());
        assert_eq!(refusal(stale), "StaleInput");
        assert_eq!(fs::read(path.join(LOG)).unwrap(), after);
    }
    #[test]
    fn parent_admission_progresses_while_a_child_tool_waits_on_held_headers() {
        let tmp = tempdir();
        let (child, child_request, release) = held_peer(chats(1), 0);
        let root = Peer::start(vec![delegate("c", "child"), response(&chat(None))]);
        let cfg = tree_config(tmp.path(), &root.url, &child.url, &child.url);
        let registry = registry(tmp.path());
        let owner = registry.session(&tmp.path().join("sessions/root")).unwrap();
        views(&owner, &["view"]);
        let launch = Launch::capture(&cfg).unwrap();
        let first = submit(
            &owner,
            "view",
            1,
            "delegate and wait",
            Some(0),
            None,
            &launch,
        )
        .unwrap();
        child_request.recv_timeout(HANG).unwrap();
        let submitting = owner.clone();
        let text = "parent input during child wait";
        let (received, worker) =
            sent(move || submit(&submitting, "view", 2, text, None, Some(first.run), &launch));
        let second = received
            .recv_timeout(HANG)
            .expect("receipt must precede child provider release");
        let second = second.unwrap().prompt_receipt().unwrap().input;
        assert!(second > first.prompt_receipt().unwrap().input);
        let records = entries(&owner.path);
        assert!(
            records
                .iter()
                .any(|r| r["type"] == "accepted" && r["input"] == second)
        );
        let child_records = entries(&owner.path.join("agents/c"));
        let parent =
            |r: &serde_json::Value| r["type"] == "accepted" && r["origin"]["kind"] == "parent";
        assert!(child_records.iter().any(parent));
        let started = |r: &serde_json::Value| {
            r["type"] == "started" && !r["inputs"].as_array().unwrap().is_empty()
        };
        assert!(child_records.iter().any(started));
        release.send(()).unwrap();
        lh_testkit::joined(worker);
        let ended = finished(&owner, "view");
        let outcome = ended.finished.last().unwrap().outcome;
        assert_eq!(outcome, Some(Outcome::Completed), "{:?}", ended.finished);
        assert_eq!(root.finish().len(), 2);
        assert_eq!(child.finish().len(), 1);
    }
    #[test]
    fn stale_idle_compaction_refuses_before_mutating_owner_or_scripted_view() {
        let tmp = tempdir();
        let (owner, _) = idle_settings_owner(tmp.path());
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        owner.attach("view", Some("attached name".into())).unwrap();
        owner.receive("view").unwrap();
        let before = fs::read(owner.path.join(LOG)).unwrap();
        let end = before.len() as u64;
        let mut link = link("child", flag());
        let parent = tmp.path().join("parent");
        link.parent = Some(Parent {
            path: parent.clone(),
            run: 7,
        });
        let ended = Failure {
            run: 7,
            recorded: true,
            done: None,
            outcome: Some(Outcome::Completed),
            error: None,
            diagnostic: None,
        };
        {
            lock(&owner.machine).revision = 9;
            let mut state = lock(&owner.state);
            (state.log_end, state.link) = (Some(end), Some(link.clone()));
            state.last = Some(ended.clone());
            let view = state.views.get_mut("view").unwrap();
            (view.run, view.ended) = (Some(ended.run), Some(ended.clone()));
        }
        let ended = serde_json::to_value(&ended).unwrap();
        let version = (owner.signal.version(), owner.signal.engine_version());
        for invalid_launch in [false, true] {
            let mut launch = Launch::capture(&cfg).unwrap();
            if invalid_launch {
                // The run guard must precede configuration restoration too.
                launch.config.clear();
            }
            for mut admit in compactions(end) {
                admit.expected = Some(7);
                admit.name = admit.scripted.then(|| "rejected name".into());
                assert_eq!(
                    refusal(owner.admit("view", 1, admit, &launch)),
                    "RuntimeChanged"
                );
                let machine = lock(&owner.machine);
                let m = &*machine;
                assert_eq!(
                    (
                        m.cfg.is_none(),
                        m.variables.is_none(),
                        m.revision,
                        m.pending.empty()
                    ),
                    (true, true, 9, true)
                );
                let state = lock(&owner.state);
                let s = &*state;
                assert!(s.busy.is_none() && s.launch.is_none() && s.handle.is_none());
                assert_eq!(s.log_end, Some(end));
                assert!(!s.settings_pending && !s.log_failed && s.pending.is_empty());
                let a = &s.admissions;
                assert!(a.routes.is_empty() && a.queued.is_empty());
                assert_eq!((a.next, a.bytes), (0, 0));
                assert_eq!(serde_json::to_value(&s.last).unwrap(), ended);
                let retained = s.link.as_ref().unwrap();
                assert_eq!(retained.label, link.label);
                let kept = retained.parent.as_ref().unwrap();
                assert_eq!((&kept.path, kept.run), (&parent, 7));
                assert!(Arc::ptr_eq(&retained.flag, &link.flag));
                assert!(!retained.flag.load(Ordering::Acquire));
                let view = &s.views["view"];
                assert!(view.receiver == Receiver::Terminal);
                assert_eq!(
                    (view.name.as_deref(), view.run),
                    (Some("attached name"), Some(7))
                );
                assert_eq!(serde_json::to_value(&view.ended).unwrap(), ended);
                drop((state, machine));
                assert!(lock(&owner.resident).is_none(), "no run was dispatched");
                assert_eq!(
                    (owner.signal.version(), owner.signal.engine_version()),
                    version
                );
                assert_eq!(fs::read(owner.path.join(LOG)).unwrap(), before);
            }
        }
    }
    #[test]
    fn control_launch_has_no_fabricated_input_receipt() {
        for admit in compactions(0) {
            let tmp = tempdir();
            let cfg = config_at(tmp.path(), "http://127.0.0.1:1/model");
            let session = viewed(tmp.path());
            let launch = Launch::capture(&cfg).unwrap();
            let admission = session.admit("view", 1, admit, &launch).unwrap();
            assert!(admission.receipt.is_none() && !admission.queued);
            assert!(admission.prompt_receipt().is_err());
            assert!(
                serde_json::to_value(&admission)
                    .unwrap()
                    .get("receipt")
                    .is_none()
            );
            let failure = finished(&session, "view").status.failure.unwrap();
            assert_eq!(failure.run, admission.run);
            assert_eq!(failure.error.as_deref(), Some("NothingToCompact"));
            assert!(!session.path.exists());
        }
    }
    fn compactions(end: u64) -> Vec<Admit> {
        let mut orders = Vec::new();
        for scripted in [false, true] {
            for text in [None, Some("summarize")] {
                for seen in [None, Some(end)] {
                    let task = Task::Compact(text.map(str::to_owned));
                    orders.push(order(task, seen, None, scripted));
                }
            }
        }
        orders
    }

    #[test]
    fn first_key_wait_admits_other_input_durably_without_accepting_the_initial_draft() {
        use std::io::{Read, Write};
        if without_shell() {
            return;
        }
        for refuse in [false, true] {
            let tmp = tempdir();
            let started = tmp.path().join("key-started");
            let release = tmp.path().join("key-release");
            fifo(&started);
            fifo(&release);
            let peer = Peer::start(if refuse {
                vec![]
            } else {
                vec![response(&chat(None))]
            });
            let cfg = config_at(tmp.path(), &peer.url);
            let command = format!(
                "printf ready > '{}'; IFS= read -r key < '{}'; {}; printf '%s' \"$key\"",
                started.display(),
                release.display(),
                if refuse { "exit 7" } else { ":" },
            );
            // The launch carries a snapshot of the loaded file, not edits to
            // a borrowed cfg; config_at's profile name is authoritative.
            let launch = Launch::capture(&edited(&cfg, |value| {
                value["profiles"][&cfg.name]["api_key_command"] = serde_json::json!(command)
            }))
            .unwrap();
            let session = owner_at(tmp.path());
            views(&session, &["initial", "other"]);
            let (arrival, waiting) = sent(move || {
                let mut bytes = Vec::new();
                fs::File::open(started)
                    .unwrap()
                    .read_to_end(&mut bytes)
                    .unwrap();
                bytes
            });
            let (initial_reply, submit) = admit_initial(&session, "initial draft", &launch);
            assert_eq!(arrival.recv_timeout(HANG).unwrap(), b"ready");
            assert!(
                !session.path.exists(),
                "a key wait alone creates no session"
            );
            unanswered(&initial_reply);
            let lh_core::projection::Reply::Start(empty) =
                session.read(lh_core::projection::Read::Head).unwrap()
            else {
                panic!("head");
            };
            assert_eq!(empty.facts.end, 0);
            assert!(empty.facts.header.is_none());
            assert!(
                !session.path.exists(),
                "Head during held key must not create a journal"
            );
            let run = session.busy().unwrap();
            let other = session.clone();
            let (receipt, queue) = sent(move || {
                let admit = prompt_admit("other durable input", Some(0), Some(run));
                other.admit_key("other", key("0000000000000002", 1), admit, &launch)
            });
            let admission = receipt
                .recv_timeout(HANG)
                .expect("receipt must precede key release");
            let input = admission.unwrap().prompt_receipt().unwrap().clone();
            let history = folded(&session.path);
            let durable = history.inputs.get(input.input).unwrap();
            assert_eq!(durable.text.as_ref(), "other durable input");
            assert!(!durable.fenced);
            assert_eq!(history.turns, 0, "no Started or request before key release");
            assert_eq!(
                st(&session, "other").queued.as_slice(),
                std::slice::from_ref(&input)
            );
            let facts = facts(&session);
            assert!(facts.header.is_some() && facts.end > 0);
            assert_eq!(facts.turns, 0);
            // Read replies must precede credential completion.
            unanswered(&initial_reply);
            let mut writer = fs::OpenOptions::new().write(true).open(release).unwrap();
            writer.write_all(b"synthetic-key\n").unwrap();
            let reply = initial_reply.recv_timeout(HANG).unwrap().unwrap();
            assert_eq!(matches!(reply, AdmitReply::Refused(_)), refuse);
            assert_eq!(matches!(reply, AdmitReply::Admitted(_)), !refuse);
            let end = finished(&session, "other");
            assert_eq!(end.returned.len(), usize::from(refuse));
            if refuse {
                assert_eq!(end.returned[0].receipt, input);
                assert!(!end.returned[0].fenced);
            }
            let pending = folded(&session.path).inputs.pending().count();
            assert_eq!(pending, usize::from(refuse));
            for thread in [waiting, queue, submit] {
                lh_testkit::joined(thread);
            }
            assert_eq!(peer.finish().len(), usize::from(!refuse));
        }
    }
    #[test]
    fn actual_insertion_and_force_are_mutually_exclusive_without_a_ram_queue() {
        for _ in 0..16 {
            let tmp = tempdir();
            let owner = owner_at(tmp.path());
            let _idle = SyntheticIdleOnPanic(&owner);
            let mut run = queued_run(&owner, &["one durable identity"]);
            let input = lock(&owner.state).pending.front().unwrap().id();
            let start = Arc::new(std::sync::Barrier::new(2));
            let mut mailbox = Mailbox {
                effect_version: 0,
                reported: Arc::new(AtomicU64::new(0)),
                owner: owner.clone(),
                run: Run {
                    id: run.id,
                    seen: run.seen,
                    handle: run.handle.clone(),
                },
                clock: Clock::test(None),
                interactive: false,
                final_end: None,
            };
            let ready = start.clone();
            let inserting = thread::spawn(move || {
                ready.wait();
                mailbox.delivering(&input)
            });
            start.wait();
            let forced = owner.send_now(run.id);
            let inserted = lh_testkit::joined(inserting);
            assert_ne!(forced, inserted.is_ok());
            if forced {
                assert_eq!(inserted.unwrap_err().name(), Error::CANCELLED);
            } else {
                assert!(lock(&owner.state).inserting.is_some());
            }
            owner.stop(run.id);
            assert!(finish_run(&owner, &mut run, false, None, Some("Cancelled")).is_none());
            assert!(lock(&owner.state).inserting.is_none());
        }
    }

    #[test]
    fn pending_recovery_does_not_pin_an_owner_and_survives_registry_eviction() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/model");
        lh_host::file::create_dir(&tmp.path().join("sessions")).unwrap();
        let path = tmp.path().join("sessions/one");
        cancelled_log(&path, &cfg, vec![accepted(1, "durable leftover")], vec![1]);
        let bytes = fs::read(path.join(LOG)).unwrap();
        let registry = registry(tmp.path());
        let recover = |owner: &Session, view: &str| {
            views(owner, &[view]);
            let recovered = offered(owner, view);
            assert_eq!(recovered.len(), 1);
            assert_eq!(recovered[0].text, "durable leftover");
            assert!(recovered[0].fenced);
            recovered[0].clone()
        };
        let owner = registry.session(&path).unwrap();
        let input = recover(&owner, "first").receipt;
        owner.resident_facts();
        assert!(!owner.retained(), "the ledger, not RAM, keeps a leftover");
        owner.detach("first");
        let old = Arc::downgrade(&owner);
        drop(owner);
        spin("idle unacknowledged recovery pinned its owner", || {
            registry.maintain();
            old.upgrade().is_none().then_some(())
        });
        let next = registry.session(&path).unwrap();
        let recovered = recover(&next, "replacement");
        assert_eq!(recovered.receipt, input);
        let replayed = fs::read(path.join(LOG)).unwrap();
        assert_eq!(replayed, bytes, "eviction/recovery never replays effects");
        next.acknowledge("replacement", recovered.sequence).unwrap();
        assert_eq!(count(&entries(&path), "acked"), 1);
        next.detach("replacement");
    }
}
