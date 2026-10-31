//! Serial admission and one worker for a session’s accepted work. The worker
//! runs follow-ups directly. The owner keeps its session's journal and history
//! for its life and lends them to the worker for accepted work; the log's lock
//! is taken per use, so other writers can still find it free between turns.
use super::{
    Failure, Finished, Receipt, Returned,
    reaper::Reaper,
    registry::{Charge, Link, Parent, QuestionBudget, Registry},
};
use crate::{
    control::{self, Notice},
    queue::Queue,
    turn::{self, ChildStart, Event, NativeHost, Sink, Task, Work},
};
use lh_core::{
    argv::Argv,
    error::{Error, Result},
};
use lh_core::{
    authority::Question,
    conversation::{PROMPT_LIMIT, Role},
    json,
};
use lh_core::{policy::Approval, record::Outcome, record::Record, record::Settings, wire::Effort};
use lh_host::client::{Admission, Admit, Launch, Status, Stop};
use lh_host::{
    clock::{Clock, Wake},
    config::Config,
    executor::Variables,
    mcp::Servers,
    session,
};
use std::{
    collections::{BTreeMap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, TryLockError, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

// The existing session filename; no new log format or admission records.
use lh_host::session::LOG;
const REPLAY_COUNT: usize = 256;
const QUESTIONS: usize = 65;
const QUESTION_BYTES: usize = 1024 * 1024;
const RETURNED: usize = 128;
const RETURNED_BYTES: usize = 2 * PROMPT_LIMIT;
// Never reuse a run id when an idle, unattached session is evicted. The
// authority incarnation changes on restart; within it ids are process-unique.
static NEXT_RUN: AtomicU64 = AtomicU64::new(0);
fn next_run() -> Result<u64> {
    NEXT_RUN
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map(|n| n + 1)
        .map_err(|_| Error::new("RuntimeRunLimit"))
}

/// A session's version: bumped on any change a view shows (a record, live
/// output, a question, settings, warming, busy, returned input), waited on by
/// watches, and passed up to a parent's views and to the authority's loop.
pub(super) struct Signal {
    version: Mutex<u64>,
    changed: Condvar,
    /// A linked child's changes show in its parent's views.
    parent: Mutex<Option<Weak<Signal>>>,
    wake: Option<Arc<Wake>>,
}
impl Signal {
    pub fn new(wake: Option<Arc<Wake>>) -> Arc<Self> {
        Arc::new(Self {
            version: Mutex::new(1),
            changed: Condvar::new(),
            parent: Mutex::new(None),
            wake,
        })
    }
    pub fn bump(&self) {
        *lock(&self.version) += 1;
        self.changed.notify_all();
        let parent = lock(&self.parent).as_ref().and_then(Weak::upgrade);
        if let Some(parent) = parent {
            parent.bump();
        }
        if let Some(wake) = &self.wake {
            wake.poke();
        }
    }
    pub fn version(&self) -> u64 {
        *lock(&self.version)
    }
    /// Every waiter looks at its `stop` again; nothing changed.
    pub fn nudge(&self) {
        let _version = lock(&self.version);
        self.changed.notify_all();
    }
    /// Pass changes on to `parent` too, or to nobody.
    pub fn follow(&self, parent: Option<&Arc<Signal>>) {
        *lock(&self.parent) = parent.map(Arc::downgrade);
    }
    /// The version once it passes `since`, `stop` says so, or `wait` ends.
    pub fn wait(&self, since: u64, wait: Duration, stop: &dyn Fn() -> bool) -> u64 {
        let clock = Clock::default();
        let end = clock.now() + wait;
        let mut version = lock(&self.version);
        while *version <= since && !stop() {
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
        *version
    }
}

pub(super) struct Session {
    pub path: PathBuf,
    sessions: Option<PathBuf>,
    registry: Weak<Registry>,
    reaper: Arc<Reaper>,
    approvals: bool,
    /// This process's authority. Run ids restart with it, so a live file is
    /// named for both: one left by an earlier daemon is never read as a new
    /// run's.
    incarnation: String,
    machine: Mutex<Machine>,
    state: Arc<Mutex<State>>,
    warming: Arc<crate::warming::Lane>,
    pub signal: Arc<Signal>,
    /// The status every view shares, built once per version.
    cache: Mutex<Option<(u64, Status)>>,
    /// How many times that status was built, for tests.
    #[cfg(test)]
    builds: std::sync::atomic::AtomicUsize,
    /// The native host's session-lived part: the session's one writer and
    /// the history it loaded, its engine and connection, kept for the
    /// owner's life; `None` while the worker holds it. Its mutex is
    /// innermost: no other lock is taken while it is held.
    log: Mutex<Option<NativeHost>>,
    #[cfg(test)]
    after_finish_publish: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    before_finish: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Refuses this session's next run id, as an exhausted counter would.
    #[cfg(test)]
    run_limit: std::sync::atomic::AtomicBool,
}
struct Machine {
    cfg: Option<Config>,
    queue: Arc<Queue>,
    servers: Option<Arc<Servers>>,
    variables: Option<Arc<Variables>>,
    pending: SettingsChange,
    /// Counts merges into `pending`, so a write of an older snapshot never
    /// clears a newer change.
    revision: u64,
    clock: Clock,
    pin: Option<Pin>,
}
struct Pin {
    work: Work,
    link: Link,
    on_end: Arc<dyn Fn() + Send + Sync>,
}
impl Pin {
    fn cancelled(&self) -> bool {
        self.work.running()
            && (self.link.flag.load(Ordering::Acquire) || self.work.flag.load(Ordering::Acquire))
    }
}
/// One bounded field-wise patch, not a queue of stale whole settings. Later
/// views replace only the fields they explicitly changed from their base.
#[derive(Clone, Default)]
struct SettingsChange {
    name: Option<Option<String>>,
    profile: Option<String>,
    effort: Option<Option<Effort>>,
    environment: Option<Option<Argv>>,
    frame_effort: Option<Effort>,
}
impl SettingsChange {
    fn new(base: Option<&Settings>, now: &Settings, effort: Option<Effort>) -> Result<Self> {
        if !lh_core::text::valid_label(&now.profile)
            || now
                .name
                .as_deref()
                .is_some_and(|name| !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidSettings"));
        }
        Ok(Self {
            name: base
                .is_none_or(|base| base.name != now.name)
                .then(|| now.name.clone()),
            profile: base
                .is_none_or(|base| base.profile != now.profile)
                .then(|| now.profile.clone()),
            effort: base
                .is_none_or(|base| base.effort != now.effort)
                .then_some(now.effort),
            environment: base
                .is_none_or(|base| base.environment != now.environment)
                .then(|| now.environment.clone()),
            frame_effort: effort,
        })
    }
    fn empty(&self) -> bool {
        self.name.is_none()
            && self.profile.is_none()
            && self.effort.is_none()
            && self.environment.is_none()
            && self.frame_effort.is_none()
    }
    fn merge(&mut self, next: Self) {
        if next.name.is_some() {
            self.name = next.name;
        }
        if next.profile.is_some() {
            self.profile = next.profile;
        }
        if next.effort.is_some() {
            self.effort = next.effort;
        }
        if next.environment.is_some() {
            self.environment = next.environment;
        }
        if next.frame_effort.is_some() {
            self.frame_effort = next.frame_effort;
        }
    }
    fn apply(&self, now: &mut Settings) {
        if let Some(name) = &self.name {
            now.name.clone_from(name);
        }
        if let Some(profile) = &self.profile {
            now.profile.clone_from(profile);
        }
        if let Some(effort) = self.effort {
            now.effort = effort;
        }
        if let Some(environment) = &self.environment {
            now.environment.clone_from(environment);
        }
    }
}
struct View {
    name: Option<String>,
    returned_through: u64,
    returned_acknowledged: u64,
    /// The last run this view admitted itself, and how it ended.
    run: Option<u64>,
    ended: Option<Failure>,
}
struct Recovery {
    prompt: Returned,
    recipient: Option<String>,
}
struct Prompt {
    receipt: Receipt,
    text: String,
    parent: bool,
}
struct Pending {
    question: Question,
    bytes: usize,
    _charge: Option<Charge>,
}
// A fresh target for each turn, even when the same worker continues it.
struct Run {
    id: u64,
    seen: Option<u64>,
    handle: control::Handle,
    output: Arc<control::Output>,
}
#[derive(Default)]
struct State {
    busy: Option<u64>,
    send_now: Option<u64>,
    // Protect a fast-tracked run until its initial prompt is recorded.
    restarted: Option<u64>,
    log_end: Option<u64>,
    initial: Option<Prompt>,
    queued: VecDeque<Prompt>,
    questions: BTreeMap<u64, Pending>,
    question_bytes: usize,
    /// The warnings published so far, with their sequence. Memory only: a
    /// warning may echo the provider or the request, which no file holds.
    warnings: VecDeque<(u64, String)>,
    sequence: u64,
    /// The run that ended last.
    last: Option<Failure>,
    views: BTreeMap<String, View>,
    returned: VecDeque<Recovery>,
    return_sequence: u64,
    returned_bytes: usize,
    settings_pending: bool,
    /// A run faulted the session's log; the next run reopens it.
    log_failed: bool,
    /// Why the last idle refresh billing was dropped, said once.
    warming_error: Option<&'static str>,
    shutting_down: bool,
    handle: Option<control::Handle>,
    link: Option<Link>,
    work: Option<Work>,
    pinned: bool,
    budget: Option<Arc<QuestionBudget>>,
}
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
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
    pub fn new(path: PathBuf, sessions: PathBuf, clock: Clock) -> Arc<Self> {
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
    pub fn registered(
        path: PathBuf,
        sessions: Option<PathBuf>,
        clock: Clock,
        registry: Weak<Registry>,
        approvals: bool,
        reaper: Arc<Reaper>,
        incarnation: String,
        wake: Option<Arc<Wake>>,
    ) -> Arc<Self> {
        let log_end = std::fs::metadata(path.join(LOG)).ok().map(|m| m.len());
        let budget = registry.upgrade().map(|registry| registry.budget.clone());
        let signal = Signal::new(wake);
        let changed = signal.clone();
        let warming = crate::warming::Lane::new(clock.clone(), Arc::new(move || changed.bump()));
        Arc::new(Self {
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
            log: Mutex::new(Some(NativeHost::new(warming.clone()))),
            warming,
            machine: Mutex::new(Machine {
                cfg: None,
                queue: Arc::new(Queue::default()),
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
            state: Arc::new(Mutex::new(State {
                log_end,
                budget,
                ..State::default()
            })),
        })
    }
    pub fn attached(&self) -> bool {
        !lock(&self.state).views.is_empty()
    }
    pub fn accepting(&self, run: u64) -> bool {
        let state = lock(&self.state);
        state.busy == Some(run)
            && !state.shutting_down
            && state.handle.as_ref().is_none_or(|handle| !handle.stopped())
            && state
                .work
                .as_ref()
                .is_none_or(|work| !work.flag.load(Ordering::Acquire))
            && state
                .link
                .as_ref()
                .is_none_or(|link| !link.flag.load(Ordering::Acquire))
    }
    pub fn link(&self) -> Option<(Link, u64)> {
        let state = lock(&self.state);
        let run = state.busy?;
        let link = state.link.as_ref()?;
        if link.flag.load(Ordering::Acquire) {
            return None;
        }
        Some((link.clone(), run))
    }
    pub fn active_work(&self) -> Option<Work> {
        lock(&self.state).work.clone()
    }
    pub fn questions(&self) -> Vec<Question> {
        lock(&self.state)
            .questions
            .values()
            .map(|pending| pending.question.clone())
            .collect()
    }
    pub fn child(self: &Arc<Self>, start: ChildStart, parent: Option<Parent>) -> Result<Work> {
        lh_host::client::valid_task(&start.task)?;
        start.cfg.validate()?;
        if !lh_core::text::valid_label(&start.label) {
            return Err(Error::new("InvalidSettings"));
        }
        let fence = self.fence()?;
        let mut machine = lock(&self.machine);
        let mut state = lock(&self.state);
        if state.shutting_down || start.link.load(Ordering::Acquire) {
            return Err(Error::new("RuntimeStopping"));
        }
        if state.busy.is_some() {
            return Err(Error::new("SessionBusy"));
        }
        state.reserve(&start.task)?;
        let run = next_run()?;
        let work = Work::new();
        let signal = self.signal.clone();
        work.on_stop(Arc::new(move || signal.bump()));
        let link = Link {
            parent,
            label: start.label,
            flag: start.link,
        };
        state.link = Some(link.clone());
        state.work = Some(work.clone());
        state.pinned = true;
        drop(state);
        let previous = machine.pin.replace(Pin {
            work: work.clone(),
            link,
            on_end: start.on_end,
        });
        let initial = match &start.task {
            Task::Prompt(text) => Some(Prompt {
                receipt: Receipt {
                    client: "parent".into(),
                    id: run,
                    run,
                    queued: false,
                },
                text: text.clone(),
                parent: true,
            }),
            _ => None,
        };
        if let Err(error) = self.begin(
            &mut machine,
            start.cfg,
            start.task,
            None,
            initial,
            run,
            None,
            start.interactive,
            start.origin,
            fence,
        ) {
            machine.pin = previous;
            let mut state = lock(&self.state);
            state.link = None;
            state.work = None;
            state.pinned = machine.pin.is_some();
            return Err(error);
        }
        Ok(work)
    }
    pub fn attach(&self, client: &str, name: Option<String>) -> Result<()> {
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
                run: None,
                ended: None,
            },
        );
        Ok(())
    }
    pub fn detach(&self, client: &str) {
        let _machine = lock(&self.machine);
        let mut state = lock(&self.state);
        state.views.remove(client);
        for recovery in &mut state.returned {
            if recovery.recipient.as_deref() == Some(client) {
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
    pub fn busy(&self) -> Option<u64> {
        lock(&self.state).busy
    }
    /// How long until this owner's warming timer can change something.
    pub fn next_tick(&self) -> Option<Duration> {
        self.warming.next_tick()
    }
    pub fn interrupt(&self) {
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
    /// Runs on a shutdown worker, outside the authority deadline loop. Even
    /// idle views may still hold this Session, so release MCP resources here
    /// rather than depending on the last transport thread's eventual drop.
    pub fn shutdown(&self) {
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
    /// Reserve before releasing this owner's last set reference. Normal
    /// eviction also checks idle/unattached under the registry map lock.
    /// Full cleanup capacity leaves MCP resources with this owner; warming
    /// is stopped before retirement and pending billing must be saved first.
    pub fn retire(&self) -> bool {
        let Some(mut machine) = try_lock(&self.machine) else {
            return false;
        };
        // The worker publishes idle only after releasing the writer and all
        // approval callbacks. It never joins a parent waiting on a child.
        if lock(&self.state).busy.is_some() {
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
        true
    }
    pub fn retained(&self) -> bool {
        let state = lock(&self.state);
        let retained = state.busy.is_some()
            || !state.returned.is_empty()
            || state.settings_pending
            || state.pinned;
        drop(state);
        retained || self.warming.retained()
    }
    /// Maintenance never owns inference or completion: it only propagates
    /// linked cancellation, ticks warming, persists idle metadata/settings,
    /// and releases finished pins. Warming timers alone retain no owner.
    pub fn maintain(&self) {
        self.maintain_settings(true);
    }
    pub fn maintain_settings(&self, settings: bool) {
        let Some(mut machine) = try_lock(&self.machine) else {
            return;
        };
        if machine.pin.as_ref().is_some_and(Pin::cancelled) {
            let handle = lock(&self.state).handle.clone();
            if let Some(handle) = handle {
                handle.stop();
            }
        }
        if machine.pin.as_ref().is_some_and(|pin| {
            !pin.work.running()
                && (pin.link.flag.load(Ordering::Acquire) || lock(&self.state).shutting_down)
        }) {
            machine.pin = None;
            lock(&self.state).pinned = false;
        }
        // No authority lock is held across the disk below.
        drop(machine);
        let (active, attached, stopping, cancelled) = {
            let state = lock(&self.state);
            (
                state.busy.is_some(),
                !state.views.is_empty(),
                state.shutting_down,
                state.handle.as_ref().is_some_and(control::Handle::stopped)
                    || state
                        .work
                        .as_ref()
                        .is_some_and(|work| work.flag.load(Ordering::Acquire))
                    || state
                        .link
                        .as_ref()
                        .is_some_and(|link| link.flag.load(Ordering::Acquire)),
            )
        };
        // Another process may have written the log since this owner did.
        // Look only when an idle refresh is due, never on every status.
        let log_end = (!active && self.warming.due())
            .then(|| std::fs::metadata(self.path.join(LOG)).map_or(0, |m| m.len()));
        let before = self.warming.status();
        self.warming
            .tick(active, attached, stopping, cancelled, log_end);
        // A refresh worker that failed while idle is said here, once: no
        // turn is running to say it (M18F4).
        if let Some(content) = self.warming.unsaid() {
            let _ = lock(&self.state).warn(content);
            self.signal.bump();
        }
        if self.warming.status() != before {
            self.signal.bump();
        }
        if settings {
            self.idle_warming();
            self.idle_settings();
        }
    }
    /// The owner's writer, locked for one idle append, unless the worker
    /// holds it. Opening it loads the log once; after that the history it
    /// holds is loaded again only when another writer changed the log.
    fn writer<'a>(
        slot: &'a mut Option<NativeHost>,
        path: &Path,
    ) -> Result<Option<&'a mut session::Session>> {
        let Some(host) = slot else {
            return Ok(None);
        };
        let flag = lh_host::cancel::Flag::new(false);
        if let Some(session) = &mut host.session {
            match session.acquire(&flag) {
                Ok(true) => {}
                Ok(false) => host.session = None,
                Err(error) => {
                    if error.name() != "SessionBusy" {
                        host.session = None;
                    }
                    return Err(error);
                }
            }
        }
        if host.session.is_none() {
            let mut session = session::Session::existing(path)?;
            session.load(&flag)?;
            host.session = Some(session);
        }
        Ok(host.session.as_mut())
    }
    /// Lets go of the writer's lock after an idle append; one whose log
    /// faulted is dropped, and the next writer opens the log again.
    fn put_back(slot: &mut Option<NativeHost>) {
        let Some(host) = slot else {
            return;
        };
        match &mut host.session {
            Some(session) if session.journal.failed => host.session = None,
            Some(session) => session.release(),
            None => {}
        }
    }
    // Idle refresh billing goes through the owner's one writer. The worker
    // appends what finishes while it holds the writer; billing the log
    // cannot take is dropped, with one warning, and never holds the owner.
    fn idle_warming(&self) {
        if lock(&self.state).busy.is_some() {
            return;
        }
        let mut appended = Vec::new();
        // Never wait behind another append: status runs this too.
        let Some(mut slot) = try_lock(&self.log) else {
            return;
        };
        if slot.is_none() {
            return;
        }
        let records = self.warming.take_records();
        if records.is_empty() {
            return;
        }
        let result: Result<()> = (|| {
            let Some(writer) = Self::writer(&mut slot, &self.path)? else {
                return Ok(());
            };
            self.warming.capacity(writer.reserve_warming());
            for warm in records {
                let record = Record::Warm(warm);
                writer.append(record.clone())?;
                self.warming.capacity(writer.reserve_warming());
                self.warming.boundary(writer.bytes());
                appended.push((record, writer.bytes()));
            }
            Ok(())
        })();
        Self::put_back(&mut slot);
        drop(slot);
        let mut state = lock(&self.state);
        for (record, end) in appended {
            let _ = state.event(Event::Record(record), end);
        }
        match result {
            Ok(()) => state.warming_error = None,
            Err(error) => {
                if state.warming_error.replace(error.name()) != Some(error.name()) {
                    let _ = state.warn(format!("cache warming not saved: {}", error.name()));
                }
            }
        }
        drop(state);
        self.signal.bump();
    }
    // Persist during idle maintenance, not admission: an admission must not
    // invalidate its caller's observed log boundary with a settings write.
    fn idle_settings(&self) {
        let ready = lock(&self.state).busy.is_none();
        if ready && let Err(error) = self.apply_settings() {
            self.settings_failed(&error);
        }
    }
    /// Accepts a settings change: idle, writes it now and answers the log
    /// range written; busy, keeps it for when the run lets the log go.
    pub fn settle(
        &self,
        expected: Option<u64>,
        base: Option<&Settings>,
        now: &Settings,
        effort: Option<Effort>,
    ) -> Result<Option<(u64, u64)>> {
        let change = SettingsChange::new(base, now, effort)?;
        // Read before the owner's locks: no disk under them.
        let exists = self.path.join(LOG).exists();
        let mut machine = lock(&self.machine);
        let state = lock(&self.state);
        if state.shutting_down {
            return Err(Error::new("RuntimeStopping"));
        }
        let busy = state.busy;
        let last_run = state.last.as_ref().map_or(0, |end| end.run);
        drop(state);
        if busy != expected && !(busy.is_none() && expected == Some(last_run)) {
            return Err(Error::new("RuntimeChanged"));
        }
        machine.pending.merge(change);
        machine.revision += 1;
        // A pre-first-turn name needs no empty session or lingering runtime.
        // Once a log/work exists, failed deferred writes must stay recoverable.
        lock(&self.state).settings_pending = !machine.pending.empty() && (busy.is_some() || exists);
        if busy.is_some() {
            return Ok(None);
        }
        drop(machine);
        match self.apply_settings() {
            Ok((_, written)) => Ok(written),
            Err(error) => {
                self.settings_failed(&error);
                Err(error)
            }
        }
    }
    /// A change that cannot be saved is dropped with one warning: a failed
    /// operation changes nothing, and nothing pending holds the runtime.
    fn settings_failed(&self, error: &Error) {
        lock(&self.machine).pending = SettingsChange::default();
        let mut state = lock(&self.state);
        state.settings_pending = false;
        let _ = state.warn(format!("settings not saved: {}", error.name()));
        drop(state);
        self.signal.bump();
    }
    /// Writes the pending settings through the owner's writer, unless the
    /// worker holds it; the change stays pending until a write takes it.
    /// Says whether it applied, and the log range it wrote.
    fn apply_settings(&self) -> Result<(bool, Option<(u64, u64)>)> {
        let (pending, revision, fallback) = {
            let machine = lock(&self.machine);
            if machine.pending.empty() {
                return Ok((true, None));
            }
            // The fallback never takes the profile's launcher: a settlement
            // of a name edit must not write a config value into a session
            // whose header already holds its own.
            let fallback = machine.cfg.as_ref().map(|cfg| Settings {
                name: None,
                profile: cfg.name.clone(),
                effort: cfg.effort,
                environment: None,
            });
            (machine.pending.clone(), machine.revision, fallback)
        };
        if !self.path.join(LOG).exists() {
            return Ok((false, None));
        }
        let mut written = Vec::new();
        let mut start = 0;
        // Behind another append the change stays pending for maintenance.
        let Some(mut slot) = try_lock(&self.log) else {
            return Ok((false, None));
        };
        let result = (|| {
            let Some(writer) = Self::writer(&mut slot, &self.path)? else {
                return Ok(false);
            };
            if writer.history.header().is_none() {
                return Ok(false);
            }
            start = writer.bytes();
            let mut settings = (writer.history.settings.clone())
                .or(fallback)
                .ok_or(Error::new("InvalidSettings"))?;
            pending.apply(&mut settings);
            let frame = match pending.frame_effort {
                Some(effort) => {
                    let mut frame =
                        (writer.history.frame.clone()).ok_or(Error::new("InvalidSession"))?;
                    if !frame.wire.efforts().contains(&effort) {
                        return Err(lh_config::settings::invalid_effort(frame.wire.efforts()));
                    }
                    frame.effort = Some(effort);
                    Some(frame)
                }
                None => None,
            };
            if writer.history.settings.as_ref() != Some(&settings) {
                let record = Record::Settings(settings);
                writer.append(record.clone())?;
                written.push((record, writer.bytes()));
            }
            if let Some(frame) = frame
                && writer.frame(frame.clone())?
            {
                written.push((Record::Frame(frame), writer.bytes()));
            }
            Ok(true)
        })();
        Self::put_back(&mut slot);
        drop(slot);
        for (record, _) in &written {
            self.warming.invalidate(match record {
                Record::Settings(_) => "settings changed",
                _ => "frame changed",
            });
        }
        let range = written.last().map(|(_, end)| (start, *end));
        let mut state = lock(&self.state);
        for (record, end) in written {
            state.event(Event::Record(record), end)?;
        }
        drop(state);
        if range.is_some() {
            self.signal.bump();
        }
        if result.as_ref().is_ok_and(|applied| *applied) {
            let mut machine = lock(&self.machine);
            if machine.revision == revision {
                machine.pending = SettingsChange::default();
                lock(&self.state).settings_pending = false;
            }
        }
        result.map(|applied| (applied, range))
    }
    /// Applied delivery only, explicit or piggybacked; never offer or claim.
    pub fn acknowledge(&self, client: &str, returned: u64) -> Result<()> {
        let changed = lock(&self.state).acknowledge(client, returned)?;
        if changed {
            self.signal.bump();
        }
        Ok(())
    }
    /// The one admission: see [`Admit`].
    pub fn admit(
        self: &Arc<Self>,
        client: &str,
        id: u64,
        admit: Admit,
        launch: &Launch,
    ) -> Result<Admission> {
        let Admit {
            task,
            seen,
            expected,
            scripted,
            name,
        } = admit;
        lh_host::client::valid_task(&task)?;
        if name
            .as_deref()
            .is_some_and(|name| !scripted || !lh_core::text::valid_label(name))
        {
            return Err(Error::new("InvalidSettings"));
        }
        // Where a new run would start, read before the owner's locks.
        let fence = self.fence()?;
        let mut machine = lock(&self.machine);
        let mut state = lock(&self.state);
        if state.shutting_down {
            return Err(Error::new("RuntimeStopping"));
        }
        // Scripted roots are idle-only, not stale-control retargeting. An
        // ordinary idle snapshot also never queues into an unseen parent run.
        if scripted && state.busy.is_some() {
            return Err(Error::new("SessionBusy"));
        }
        if state.busy != expected {
            return Err(Error::new("RuntimeChanged"));
        }
        // Reserve all still-undelivered input together. A stalled recovery
        // holder does not block independent work that fits the same limits.
        state.reserve(&task)?;
        if let Some(run) = state.busy {
            let Task::Prompt(text) = task else {
                return Err(Error::new("SessionBusy"));
            };
            if machine.pin.as_ref().is_some_and(Pin::cancelled)
                || state.handle.as_ref().is_none_or(control::Handle::stopped)
            {
                return Err(Error::new("RuntimeStopping"));
            }
            let receipt = Receipt {
                client: client.into(),
                id,
                run,
                queued: true,
            };
            machine.queue.push(&text)?;
            state.queued.push_back(Prompt {
                receipt: receipt.clone(),
                text,
                parent: false,
            });
            let log_end = state.log_end;
            drop(state);
            drop(machine);
            self.signal.bump();
            return Ok(Admission { receipt, log_end });
        }
        let attachment_name = state.views.get(client).and_then(|view| view.name.clone());
        state.link = None;
        state.work = None;
        drop(state);
        let cfg = launch.load()?;
        // An idle edit/rename/profile application uses the existing log lock
        // independently. Do not retain a writer lock or attachment-time name.
        let run = next_run()?;
        let receipt = Receipt {
            client: client.into(),
            id,
            run,
            queued: false,
        };
        let initial = match &task {
            Task::Prompt(text) => Some(Prompt {
                receipt: receipt.clone(),
                text: text.clone(),
                parent: false,
            }),
            _ => None,
        };
        let name = if scripted {
            name
        } else if fence.0.is_none_or(|end| end == 0) {
            machine.pending.name.clone().unwrap_or(attachment_name)
        } else {
            None
        };
        let log_end = self.begin(
            &mut machine,
            cfg,
            task,
            seen,
            initial,
            run,
            name,
            !scripted,
            None,
            fence,
        )?;
        if let Some(view) = lock(&self.state).views.get_mut(client) {
            view.run = Some(run);
            view.ended = None;
        }
        Ok(Admission { receipt, log_end })
    }
    /// Where a new run's records start, read before any owner lock: the
    /// owner's journal end while its writer is idle and current, else the
    /// log's last whole line on disk. True when it is the journal's.
    fn fence(&self) -> Result<(Option<u64>, bool)> {
        if let Some(slot) = try_lock(&self.log)
            && let Some(writer) = slot.as_ref().and_then(|host| host.session.as_ref())
            && writer.unchanged()
        {
            return Ok((Some(writer.bytes()), true));
        }
        Ok((session::complete_end(&self.path)?, false))
    }
    #[allow(clippy::too_many_arguments)]
    fn begin(
        self: &Arc<Self>,
        machine: &mut Machine,
        cfg: Config,
        task: Task,
        seen: Option<u64>,
        initial: Option<Prompt>,
        run: u64,
        name: Option<String>,
        interactive: bool,
        origin: Option<lh_core::trace::Origin>,
        fence: (Option<u64>, bool),
    ) -> Result<Option<u64>> {
        if machine
            .variables
            .as_ref()
            .is_some_and(|variables| !variables.serves(&cfg.variables))
        {
            // Capacity is reserved before taking/swapping anything. The
            // worker alone takes the old map and batch-stops its processes.
            if let Some(servers) = &machine.servers {
                self.reaper.try_retire(servers)?;
                machine.servers = None;
            }
        }
        // The worker takes the owner's writer before any idle write can
        // move the log past this fence; the turn takes its lock, so a log
        // another writer holds refuses the run, not the admission. The fence
        // is the journal's end when the writer it lends is current, else the
        // complete boundary read before the owner's locks: never raw length
        // or a stale caller's seen, so a refused start does not replay work.
        let host = lock(&self.log).take().ok_or(Error::new("SessionBusy"))?;
        let give_back = |mut host: NativeHost| {
            if let Some(session) = host.session.as_mut() {
                session.release();
            }
            *lock(&self.log) = Some(host);
        };
        let log_end = match (&host.session, fence) {
            (Some(writer), (_, true)) => Some(writer.bytes()),
            (_, (end, _)) => end,
        };
        // Even an unobserved idle start gets a guard against intervening
        // writes and an exact completion boundary.
        let seen = Some(seen.unwrap_or(log_end.unwrap_or(0)));
        let clock = machine.clock.clone();
        machine
            .servers
            .get_or_insert_with(|| Arc::new(Servers::new(clock)));
        machine.variables = Some(cfg.variables.clone());
        let target = self.target(run, seen);
        {
            let mut state = lock(&self.state);
            if state.shutting_down {
                drop(state);
                give_back(host);
                return Err(Error::new("RuntimeStopping"));
            }
            state.log_end = log_end;
            state.busy = Some(run);
            state.log_failed = false;
            state.restarted = None;
            state.initial = initial;
            state.handle = Some(target.handle.clone());
        }
        self.warming.invalidate("waiting for real request");
        self.warming.set_active(true);
        let session = self.clone();
        let interactive = interactive && self.approvals;
        let worker_cfg = cfg.clone();
        // A worker that cannot start drops the host it was lent.
        if let Err(error) = std::thread::Builder::new()
            .name("session".into())
            .spawn(move || session.work(worker_cfg, task, name, target, interactive, origin, host))
        {
            let mut state = lock(&self.state);
            state.busy = None;
            state.initial = None;
            state.handle = None;
            drop(state);
            self.warming.set_active(false);
            give_back(NativeHost::new(self.warming.clone()));
            return Err(error.into());
        }
        machine.cfg = Some(cfg);
        self.signal.bump();
        Ok(log_end)
    }
    fn target(&self, id: u64, seen: Option<u64>) -> Run {
        let state = self.state.clone();
        let signal = self.signal.clone();
        let output: Arc<control::Output> = Arc::new(move |notice| {
            let mut state = lock(&state);
            // No transport or machine access from these bounded callbacks.
            let result = match notice {
                Notice::Approval {
                    id: question,
                    request,
                    child,
                    why,
                } => state.question(super::question(question, id, &request, child, why)),
                Notice::Resolved { id } => {
                    if let Some(pending) = state.questions.remove(&id) {
                        state.question_bytes -= pending.bytes;
                    }
                    Ok(())
                }
            };
            drop(state);
            signal.bump();
            result
        });
        Run {
            id,
            seen,
            handle: control::Handle::new(&output),
            output,
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn work(
        self: Arc<Self>,
        mut cfg: Config,
        mut task: Task,
        mut name: Option<String>,
        mut run: Run,
        interactive: bool,
        mut origin: Option<lh_core::trace::Origin>,
        mut host: NativeHost,
    ) {
        let (mut servers, queue, clock) = {
            let machine = lock(&self.machine);
            (
                Some(machine.servers.as_ref().expect("admitted MCP set").clone()),
                machine.queue.clone(),
                machine.clock.clone(),
            )
        };
        let incarnation = self.incarnation.clone();
        let mut configure_warming = true;
        // Where the log ends after each record the turn reports.
        let reported = AtomicU64::new(0);
        // A live line shows: the views of the run read it.
        let lines: Arc<dyn Fn() + Send + Sync> = {
            let signal = self.signal.clone();
            Arc::new(move || signal.bump())
        };
        loop {
            let mut done = None;
            let mut emit = |event| {
                // Turn already invalidates frame/history edits. Settings
                // emitted by its settlement also end the prior snapshot.
                if matches!(&event, Event::Record(Record::Settings(_))) {
                    self.warming.invalidate("settings changed");
                }
                if let Event::Record(record @ Record::Done { .. }) = event {
                    done = Some(record);
                    Ok(())
                } else {
                    // A record or a warning shows; what the live file says
                    // shows when its line lands.
                    let shows = matches!(&event, Event::Record(_) | Event::Warning { .. });
                    let result = lock(&self.state).event(event, reported.load(Ordering::Acquire));
                    if shows {
                        self.signal.bump();
                    }
                    result
                }
            };
            let mut approve = |request: &turn::Request, why: &str| {
                run.handle
                    .approve(&run.output, request, None, why, run.handle.flag())
            };
            let spawn = self.registry.upgrade().map_or_else(
                || {
                    Arc::new(|_: ChildStart| Err(Error::new("RuntimeUnavailable")))
                        as Arc<turn::Spawn>
                },
                |registry| {
                    registry.spawn(Some(Parent {
                        path: self.path.clone(),
                        run: run.id,
                    }))
                },
            );
            // A launcher `/environment` set before the first turn is still
            // pending: the header that turn writes records it, and the
            // settings record that follows says the same thing.
            let pending = lock(&self.machine).pending.environment.clone().flatten();
            if let Some(launcher) = pending {
                cfg.profile.environment = launcher;
            }
            let mut faulted = false;
            let mut done_at = None;
            let result = catch_unwind(AssertUnwindSafe(|| {
                // Client setup may read a custom CA file. Do it once for the
                // accepted worker, outside both owner locks, like inference.
                if configure_warming {
                    configure_warming = false;
                    self.warming.configure(cfg.file.cache_warming);
                }
                let mut sink = Sink {
                    faulted: false,
                    origin: origin.take(),
                    spawn,
                    live: None,
                    incarnation: Some(&incarnation),
                    wake: Some(lines.clone()),
                    run: run.id,
                    emit: &mut emit,
                    approve: interactive.then_some(&mut approve as &mut turn::Approve),
                    queued: Some(&queue),
                    servers: servers.as_deref().expect("active MCP set"),
                    sessions: self.sessions.as_deref(),
                    seen: run.seen,
                    done_at: None,
                    end: Some(&reported),
                };
                let result = turn::run(
                    &cfg,
                    &task,
                    &self.path,
                    &mut host,
                    name.as_deref(),
                    &mut sink,
                    run.handle.flag(),
                    &clock,
                );
                faulted = sink.faulted;
                done_at = sink.done_at;
                result
            }));
            // A worker that panicked may have stopped inside an append: what
            // its writer holds is uncertain, so it is let go and the next
            // run opens the log again.
            if result.is_err() {
                host.session = None;
            }
            // The log stays faulted for every view until a run reopens it.
            if faulted {
                lock(&self.state).log_failed = true;
                self.signal.bump();
            }
            // Approval publication and resolution finish before completion,
            // including engine/output unwinds. No session lock is held.
            run.handle.close();
            let failed = result.is_err();
            let result = result.unwrap_or_else(|_| Err(Error::new("RuntimeEngineFailed")));
            let recorded = !failed && !faulted && done.is_some() && done_at.is_some();
            let seen = match (failed || faulted, &host.session) {
                (false, Some(writer)) => Some(writer.bytes()),
                _ => run.seen,
            };
            let diagnostic = if failed {
                None
            } else {
                result.as_ref().err().map(crate::runtime::diagnostic)
            };
            let (outcome, error) = match result {
                Ok(outcome) => (Some(outcome), None),
                Err(error) => (None, Some(error.name().to_owned())),
            };
            let end = Finished {
                run: run.id,
                recorded,
                done: if failed { None } else { done },
                diagnostic,
                outcome,
                error,
                log_end: seen,
                sequence: 0,
            };
            #[cfg(test)]
            {
                let before = lock(&self.before_finish).take();
                if let Some(before) = before {
                    before();
                }
            }
            let next = self.finish(&mut run, end, &mut servers, &mut host);
            let Some(text) = next else {
                return;
            };
            task = Task::Prompt(text);
            name = None;
        }
    }
    /// Publish this run and recover input in one transaction. A follow-up
    /// keeps the worker's full configuration, environment and MCP set.
    fn next_run(&self) -> Result<u64> {
        #[cfg(test)]
        if self.run_limit.load(Ordering::Relaxed) {
            return Err(Error::new("RuntimeRunLimit"));
        }
        next_run()
    }
    fn finish(
        &self,
        run: &mut Run,
        mut end: Finished,
        servers: &mut Option<Arc<Servers>>,
        host: &mut NativeHost,
    ) -> Option<String> {
        let machine = lock(&self.machine);
        let mut notify = None;
        let parent_cancelled = machine.pin.as_ref().is_some_and(Pin::cancelled);
        let stopped = run.handle.stopped() || parent_cancelled;
        let remaining = machine.queue.take();
        let mut state = lock(&self.state);
        assert_eq!(state.busy, Some(run.id));
        let send_now = state.send_now.take() == Some(run.id);
        if end.recorded {
            // The log holds this turn's Done: a view reads it there, not here.
            end.done = None;
            state.log_end = end.log_end;
        }
        if state.shutting_down {
            end.outcome = None;
            end.error = Some("RuntimeInterrupted".into());
        }
        let forced = send_now
            && end.recorded
            && !parent_cancelled
            && (end.error.as_deref() == Some("Cancelled")
                || (end.error.is_none() && end.outcome == Some(Outcome::Completed)));
        let mut prompts = VecDeque::new();
        if let Some(initial) = state.initial.take()
            && (forced || !initial.parent)
        {
            prompts.push_back(initial);
        }
        let queued = std::mem::take(&mut state.queued);
        // A durable callback may precede Queue.pop even on an unwind. Only
        // the unrecorded suffix in admission metadata is recoverable.
        debug_assert!(remaining.len() >= queued.len());
        debug_assert!(
            remaining.ends_with(&queued.iter().map(|p| p.text.clone()).collect::<Vec<_>>())
        );
        prompts.extend(queued);
        debug_assert!(
            !send_now || !prompts.is_empty(),
            "fenced input must remain queued"
        );
        // A follow-up starts only after a Done the log made durable: one it
        // could not keep faulted the log, and nothing may build on it.
        let next = (!state.shutting_down
            && (forced || (end.recorded && end.outcome == Some(Outcome::Completed) && !stopped))
            && !prompts.is_empty())
        .then(|| {
            self.next_run()
                .map(|id| (id, host.session.as_ref().map(session::Session::bytes)))
        })
        .and_then(|next| {
            // Its prompts come back to the views; the warning says why.
            next.inspect_err(|error| {
                let _ = state.warn(format!("follow-up not started: {}", error.name()));
            })
            .ok()
        });
        let guard = state.log_end.or(end.log_end);
        end.log_end = state.log_end;
        let result = if stopped {
            Err(Error::new(Error::CANCELLED))
        } else if let Some(error) = &end.error {
            Err(Error::new("ChildFailed").with(lh_core::error::Fact::Reason(error.clone())))
        } else {
            Ok(end.outcome.unwrap_or(Outcome::Completed))
        };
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
        let text = if let Some((id, tail)) = next {
            let first = prompts.pop_front().expect("nonempty follow-up");
            let text = first.text.clone();
            for prompt in &prompts {
                machine
                    .queue
                    .push(&prompt.text)
                    .expect("previously bounded queue");
            }
            state.queued = prompts;
            state.initial = Some(first);
            if forced {
                machine.queue.defer_compaction();
            }
            state.restarted = forced.then_some(id);
            *run = self.target(id, guard.or(Some(tail.unwrap_or(0))));
            state.busy = Some(id);
            state.log_end = tail;
            state.handle = Some(run.handle.clone());
            Some(text)
        } else {
            // Release the worker's set reference before advertising idle, so
            // shutdown can retire it without waiting for this thread to exit.
            drop(servers.take());
            // The writer goes back before idle is published: the next
            // admission or idle append finds it.
            *lock(&self.log) = Some(std::mem::take(host));
            // A failed follow-up setup must never offer a parent's prompt
            // as recoverable view input, even after forced eligibility.
            prompts.retain(|prompt| !prompt.parent);
            state.give_back(prompts);
            state.busy = None;
            state.restarted = None;
            state.handle = None;
            state.work = None;
            state.link = None;
            if let Some(pin) = &machine.pin
                && pin.work.running()
            {
                pin.work.finish(result);
                notify = Some(pin.on_end.clone());
            }
            None
        };
        let stop_warming = state.shutting_down || state.views.is_empty() || stopped;
        drop(state);
        self.signal.bump();
        if text.is_none() {
            // turn::run has returned and released the writer before finish.
            // Keep the lane active across accepted follow-ups, and leave all
            // pending billing available to idle maintenance or the next Turn.
            self.warming.set_active(false);
            if stop_warming {
                self.warming.stop();
            }
        }
        #[cfg(test)]
        if let Some(after) = lock(&self.after_finish_publish).take() {
            after();
        }
        drop(machine);
        // Never call into a parent under machine/state locks.
        if let Some(notify) = notify {
            notify();
        }
        text
    }
    pub fn answer(&self, run: u64, id: u64, approval: Approval) -> bool {
        let _machine = lock(&self.machine);
        if !self.accepting(run) {
            return false;
        }
        let handle = lock(&self.state).handle.clone();
        handle.is_some_and(|handle| handle.answer(id, approval))
    }
    pub fn send_now(&self, run: u64) -> bool {
        let machine = lock(&self.machine);
        let mut state = lock(&self.state);
        if state.busy != Some(run)
            || state.shutting_down
            || machine.pin.as_ref().is_some_and(Pin::cancelled)
            || state.handle.as_ref().is_none_or(control::Handle::stopped)
            || state.send_now.is_some()
            || (state.initial.is_some() && state.restarted == Some(run))
            || state.queued.is_empty()
            || !machine.queue.close_for_send()
        {
            return false;
        }
        state.send_now = Some(run);
        let handle = state.handle.clone().expect("running handle");
        // stop synchronously publishes Resolved, which takes state again.
        drop(state);
        self.warming.stop();
        handle.stop();
        true
    }
    pub fn stop(&self, run: u64) -> Stop {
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
        // Ordinary stop overrides send-now even if that intent stopped the
        // same handle already. Never carry restart authorization past Ctrl-C.
        self.warming.stop();
        handle.stop();
        Stop::Stopped
    }
    /// What no view can read from the session's files, whole, with no
    /// children: an owner on its own, for tests.
    #[cfg(test)]
    pub fn status(
        &self,
        client: &str,
        returned: u64,
        warnings: u64,
        claim: bool,
    ) -> Result<Status> {
        self.view(client, returned, warnings, claim, &|_| Vec::new())
            .map(|(_, status)| status)
    }
    /// `client`'s status, with the version it was built at. The part every
    /// view shares is built once per version, with `children`'s questions
    /// for the run holding the session; only this view's input, own run end
    /// and new warnings are its own.
    pub fn view(
        &self,
        client: &str,
        returned: u64,
        warnings: u64,
        claim: bool,
        children: &dyn Fn(u64) -> Vec<Question>,
    ) -> Result<(u64, Status)> {
        let inputs = {
            let mut state = lock(&self.state);
            if returned > state.return_sequence || warnings > state.sequence {
                return Err(Error::new("RuntimeCursor"));
            }
            state.recover(client, returned, claim)?
        };
        let (version, mut status) = self.shared(children);
        // A run's end and its idle state are published together: read after
        // the shared part, the end is never older than the busy it shows.
        let ended = (lock(&self.state).views.get(client)).and_then(|view| view.ended.clone());
        status.returned = inputs;
        status.ended = ended;
        status.warnings.retain(|(sequence, _)| *sequence > warnings);
        Ok((version, status))
    }
    /// The status every view shares at the current version.
    fn shared(&self, children: &dyn Fn(u64) -> Vec<Question>) -> (u64, Status) {
        let mut cache = lock(&self.cache);
        // Read before building: a change during the build makes a newer one.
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
                seen: state.log_end,
                queued: state
                    .initial
                    .iter()
                    .chain(state.queued.iter())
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
    pub fn builds(&self) -> usize {
        self.builds.load(Ordering::Relaxed)
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.warming.stop();
        let machine = self
            .machine
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        if machine.servers.is_none() {
            return;
        }
        // Registry removal first retires idle owners; Registry destruction
        // transfers remaining owners to its one cleanup worker. Standalone
        // unit owners use this cooperative fallback; no worker is joined.
        self.shutdown();
    }
}
impl State {
    fn reserve(&self, task: &Task) -> Result<()> {
        let pending = self.initial.iter().chain(self.queued.iter());
        let (count, bytes) = pending.fold(
            (self.returned.len(), self.returned_bytes),
            |(count, bytes), prompt| (count + 1, bytes + prompt.text.len()),
        );
        let (count, bytes) = match task {
            Task::Prompt(text) => (count + 1, bytes + text.len()),
            _ => (count, bytes),
        };
        if count > RETURNED || bytes > RETURNED_BYTES {
            return Err(Error::new("RuntimeReturnedPending"));
        }
        Ok(())
    }
    /// True when it retired input.
    fn acknowledge(&mut self, client: &str, acknowledged: u64) -> Result<bool> {
        let view = self.views.get(client).ok_or(Error::new("RuntimeView"))?;
        // Keep the latest applied cursor idempotent after its receipts have
        // been released. A zero cursor never acknowledges delivery.
        if acknowledged == 0 || acknowledged == view.returned_acknowledged {
            return Ok(false);
        }
        if acknowledged > view.returned_through
            || !self.returned.iter().any(|recovery| {
                recovery.recipient.as_deref() == Some(client)
                    && recovery.prompt.sequence == acknowledged
            })
        {
            return Err(Error::new("RuntimeCursor"));
        }
        self.returned.retain(|recovery| {
            !(recovery.recipient.as_deref() == Some(client)
                && recovery.prompt.sequence <= acknowledged)
        });
        self.returned_bytes = self
            .returned
            .iter()
            .map(|recovery| recovery.prompt.text.len())
            .sum();
        self.views
            .get_mut(client)
            .expect("validated view")
            .returned_acknowledged = acknowledged;
        Ok(true)
    }
    fn recover(&mut self, client: &str, acknowledged: u64, claim: bool) -> Result<Vec<Returned>> {
        self.acknowledge(client, acknowledged)?;
        let offered = self
            .views
            .get(client)
            .expect("attached view")
            .returned_through;
        let mut returned = Vec::new();
        for recovery in &mut self.returned {
            // Only an orphan can be claimed by a different view. A stalled
            // but attached origin keeps its input, even if another view polls.
            if claim
                && recovery.recipient.is_none()
                && !self.views.contains_key(&recovery.prompt.receipt.client)
            {
                recovery.recipient = Some(client.into());
                // A late orphan must not fall under a cursor this receiver
                // already applied (or offered to a background UI channel).
                // Receipt identity is unchanged; only its delivery advances.
                if recovery.prompt.sequence <= offered {
                    self.return_sequence += 1;
                    recovery.prompt.sequence = self.return_sequence;
                }
            }
            if recovery.recipient.as_deref() == Some(client) {
                returned.push(recovery.prompt.clone());
            }
        }
        returned.sort_by_key(|input| input.sequence);
        if let Some(last) = returned.last() {
            let view = self.views.get_mut(client).expect("attached view");
            view.returned_through = view.returned_through.max(last.sequence);
        }
        Ok(returned)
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
            },
        );
        Ok(())
    }
    /// Publishes `event`; a record's ends the log at `log_end`.
    fn event(&mut self, event: Event, log_end: u64) -> Result<()> {
        if let Event::Warning { content } = &event {
            // No file may hold a warning: it can echo the provider's words.
            self.warn(content.clone())?;
        }
        if let Event::Record(record) = &event {
            // Record callbacks are already durable. Consume admission
            // metadata before any fallible observation, or a failed stat
            // could return a prompt the engine has already delivered.
            let mut parent = false;
            if let Record::Message { message } = record
                && message.role == Role::User
                && message.prompt.is_none()
            {
                if self
                    .initial
                    .as_ref()
                    .is_some_and(|p| message.content.as_deref() == Some(p.text.as_str()))
                {
                    parent = self.initial.take().is_some_and(|initial| initial.parent);
                } else if self
                    .queued
                    .front()
                    .is_some_and(|p| message.content.as_deref() == Some(p.text.as_str()))
                {
                    self.queued.pop_front();
                }
            }
            // A parent delivery cutoff is published only when actually known.
            self.log_end = Some(log_end);
            if parent && let Some(work) = &self.work {
                work.delivered(log_end);
            }
        }
        Ok(())
    }
    /// The one thing no file may hold: a warning can echo what the provider
    /// said or what was asked. Memory only, bounded, and never on disk.
    fn warn(&mut self, content: String) -> Result<()> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or(Error::new("RuntimeEventLimit"))?;
        self.warnings.push_back((self.sequence, content));
        while self.warnings.len() > REPLAY_COUNT {
            self.warnings.pop_front();
        }
        Ok(())
    }
    fn give_back(&mut self, prompts: VecDeque<Prompt>) {
        for prompt in prompts {
            // Admission reserves these limits; recovery never truncates text.
            assert!(self.returned.len() < RETURNED);
            assert!(self.returned_bytes + prompt.text.len() <= RETURNED_BYTES);
            self.return_sequence += 1;
            self.returned_bytes += prompt.text.len();
            let recipient = self
                .views
                .contains_key(&prompt.receipt.client)
                .then(|| prompt.receipt.client.clone());
            self.returned.push_back(Recovery {
                prompt: Returned {
                    receipt: prompt.receipt,
                    text: prompt.text,
                    sequence: self.return_sequence,
                },
                recipient,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::Message;
    use lh_testkit::{HANG, Peer, chat, response, tempdir};
    use serde_json::json;
    use std::{fs, sync::atomic::AtomicBool, thread, time::Instant};
    const REPLAY_BYTES: usize = 2 * 1024 * 1024;
    /// The log's length, as the writer reports it after an append.
    fn log_len(path: &Path) -> u64 {
        fs::metadata(path.join(LOG)).map_or(0, |meta| meta.len())
    }

    /// What a view reads, from `status` alone, in the shape these tests
    /// check: the run ends after run `after` (the last run end, which
    /// status keeps), and this view's delivery cursor. The authority's loop
    /// maintains its owners; here the reader stands in for it first.
    struct Update {
        questions: Vec<Question>,
        finished: Vec<Finished>,
        returned: Vec<Returned>,
        pending: Vec<Receipt>,
        busy: Option<u64>,
        log_end: Option<u64>,
        finished_cursor: u64,
        returned_cursor: u64,
        /// The status it was read from, as the socket carries it.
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
    /// The one admission, in the argument order these tests grew up with.
    /// `queue` is gone: the same busy run queues a prompt.
    #[allow(clippy::too_many_arguments)]
    fn admit(
        session: &Arc<Session>,
        client: &str,
        id: u64,
        task: Task,
        seen: Option<u64>,
        _queue: bool,
        expected: Option<u64>,
        launch: &Launch,
    ) -> Result<Receipt> {
        let admit = Admit {
            task,
            seen,
            expected,
            scripted: false,
            name: None,
        };
        session
            .admit(client, id, admit, launch)
            .map(|admission| admission.receipt)
    }
    fn start_scripted(
        session: &Arc<Session>,
        client: &str,
        id: u64,
        task: Task,
        seen: Option<u64>,
        name: Option<String>,
        launch: &Launch,
    ) -> Result<Admission> {
        let admit = Admit {
            task,
            seen,
            expected: None,
            scripted: true,
            name,
        };
        session.admit(client, id, admit, launch)
    }
    fn submit_target(
        session: &Arc<Session>,
        client: &str,
        id: u64,
        text: String,
        seen: Option<u64>,
        expected: Option<u64>,
        launch: &Launch,
    ) -> Result<Receipt> {
        admit(
            session,
            client,
            id,
            Task::Prompt(text),
            seen,
            true,
            expected,
            launch,
        )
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
    fn tree_poll(
        registry: &Registry,
        session: &Session,
        client: &str,
        after: u64,
        returned: u64,
    ) -> Result<Update> {
        registry.maintain();
        let (_, status) = registry.status(session, client, returned, 0, true)?;
        Ok(update(session, client, after, status))
    }

    // Synthetic post-turn boundaries exercise the production finish step;
    // only a real follow-up needs a worker, since no preceding turn ran here.
    struct Completion {
        recorded: bool,
        done: Option<Record>,
        diagnostic: Option<crate::runtime::Diagnostic>,
        outcome: Option<Outcome>,
        error: Option<String>,
        seen: Option<u64>,
    }
    fn finish_fixture(session: &Arc<Session>, end: Completion, interactive: bool) {
        let id = lock(&session.state).busy.expect("fixture run");
        let mut run = session.target(id, end.seen);
        let next = session.finish(
            &mut run,
            Finished {
                run: id,
                recorded: end.recorded,
                done: end.done,
                diagnostic: end.diagnostic,
                outcome: end.outcome,
                error: end.error,
                log_end: end.seen,
                sequence: 0,
            },
            &mut None,
            &mut NativeHost::default(),
        );
        if let Some(text) = next {
            let cfg = lock(&session.machine)
                .cfg
                .clone()
                .expect("fixture configuration");
            let session = session.clone();
            thread::spawn(move || {
                session.work(
                    cfg,
                    Task::Prompt(text),
                    None,
                    run,
                    interactive,
                    None,
                    NativeHost::default(),
                )
            });
        }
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
    fn queued_run(session: &Session, texts: &[&str]) -> Run {
        let run = session.target(next_run().unwrap(), Some(0));
        let machine = lock(&session.machine);
        let mut state = lock(&session.state);
        state.busy = Some(run.id);
        state.handle = Some(run.handle.clone());
        for (index, text) in texts.iter().enumerate() {
            machine.queue.push(text).unwrap();
            let mut pending = prompt(index as u64 + 1, text);
            pending.receipt.run = run.id;
            state.queued.push_back(pending);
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
        let end = Finished {
            run: run.id,
            recorded,
            done: None,
            diagnostic: None,
            outcome,
            error: error.map(str::to_owned),
            log_end: Some(0),
            sequence: 0,
        };
        session.finish(run, end, &mut None, &mut NativeHost::default())
    }
    fn config_at(path: &std::path::Path, endpoint: &str) -> Config {
        let config_path = path.join("config.json");
        lh_testkit::write(
            &config_path,
            lh_testkit::config(json!({
                "endpoint": endpoint, "model": "synthetic",
            })),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        cfg
    }
    fn warming_owner(path: &Path) -> (Arc<Session>, Clock) {
        let cfg = config_at(path, "http://127.0.0.1:1/chat/completions");
        let clock = Clock::test(None);
        let owner = Session::new(path.join("session"), path.join("sessions"), clock.clone());
        let (mut writer, _) = session::Session::open(&owner.path).unwrap();
        writer
            .start(
                lh_core::record::Header {
                    environment: cfg.profile.environment.clone(),
                    created_ms: clock.wall_ms(),
                },
                lh_host::config::frame(&cfg, &[]),
            )
            .unwrap();
        drop(writer);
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
    fn take_warms(owner: &Session) -> Vec<crate::record::Warm> {
        owner.warming.take_records()
    }
    fn warnings(owner: &Session) -> Vec<String> {
        let state = lock(&owner.state);
        state
            .warnings
            .iter()
            .map(|(_, text)| text.clone())
            .collect()
    }
    #[test]
    fn an_idle_tick_says_a_failed_refresh_worker_once() {
        let tmp = tempdir();
        let (owner, _clock) = warming_owner(tmp.path());
        owner.warming.panicking();
        while owner.warming.retained() {
            owner.maintain();
            std::thread::yield_now();
        }
        owner.maintain();
        assert_eq!(
            warnings(&owner),
            ["cache warming failed: WarmingWorkerFailed"]
        );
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
        owner.maintain();
        lock(&owner.state).busy = None;
        assert_eq!(take_warms(&owner), vec![record.clone()], "work appends it");
        // Another writer holds the log: the billing is dropped with one
        // warning, and nothing pending keeps the owner.
        let writer = session::Session::existing(&owner.path).unwrap();
        for _ in 0..2 {
            owner.warming.pend(vec![record.clone()]);
            owner.maintain();
            assert!(take_warms(&owner).is_empty());
        }
        assert_eq!(warnings(&owner), ["cache warming not saved: SessionBusy"]);
        assert!(!owner.retained());
        assert_eq!(fs::read(owner.path.join(LOG)).unwrap(), before);
        drop(writer);
        owner.warming.pend(vec![record.clone()]);
        owner.maintain();
        owner.maintain();
        let bytes = fs::read(owner.path.join(LOG)).unwrap();
        let records = session::range(&owner.path, before.len() as u64, bytes.len() as u64).unwrap();
        assert_eq!(records.len(), 1, "a record is appended once");
        assert!(matches!(&records[0].1, Record::Warm(saved) if saved == &record));
        assert_eq!(lock(&owner.state).log_end, Some(bytes.len() as u64));
    }
    #[test]
    fn a_damaged_log_drops_idle_billing_and_never_keeps_the_runtime() {
        let tmp = tempdir();
        let (owner, clock) = warming_owner(tmp.path());
        let mut damaged = fs::read(owner.path.join(LOG)).unwrap();
        damaged.extend_from_slice(b"not a record\n");
        fs::write(owner.path.join(LOG), &damaged).unwrap();
        owner.warming.pend(vec![warm(&clock, 1)]);
        owner.maintain();
        assert!(take_warms(&owner).is_empty());
        assert_eq!(warnings(&owner).len(), 1);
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
        let before = fs::metadata(owner.path.join(LOG)).unwrap().len();
        let first = warm(&clock, 1);
        let mut invalid = warm(&clock, 2);
        invalid.exchange.body_sha256.clear();
        owner
            .warming
            .pend(vec![first.clone(), invalid, warm(&clock, 3)]);
        owner.maintain();
        assert!(take_warms(&owner).is_empty());
        assert_eq!(warnings(&owner), ["cache warming not saved: InvalidRecord"]);
        let end = fs::metadata(owner.path.join(LOG)).unwrap().len();
        let records = session::range(&owner.path, before, end).unwrap();
        assert_eq!(records.len(), 1);
        assert!(matches!(&records[0].1, Record::Warm(saved) if saved == &first));
        assert_eq!(lock(&owner.state).log_end, Some(end));
    }
    #[test]
    fn an_idle_watched_owner_builds_and_answers_nothing_over_timer_ticks() {
        let tmp = tempdir();
        let (owner, clock) = warming_owner(tmp.path());
        owner.attach("view", None).unwrap();
        owner.attach("other", None).unwrap();
        // The first tick takes in the attached views.
        owner.maintain();
        let (version, _) = owner.view("view", 0, 0, false, &|_| Vec::new()).unwrap();
        let builds = owner.builds();
        let watched = owner.clone();
        let watch = thread::spawn(move || watched.signal.wait(version, HANG, &|| false));
        let started = Instant::now();
        // An idle owner has no timer due, and its ticks change nothing: a
        // thousand status calls share one build and answer no watch.
        for _ in 0..1000 {
            assert_eq!(owner.next_tick(), None);
            owner.maintain();
            clock.advance(Duration::from_secs(1));
            let (now, status) = owner.view("view", 0, 0, false, &|_| Vec::new()).unwrap();
            assert_eq!(now, version);
            assert!(status.busy.is_none());
        }
        assert!(started.elapsed() < HANG, "status calls waited");
        assert_eq!(owner.builds(), builds, "an unchanged status is built once");
        assert!(!watch.is_finished(), "no change, no watch reply");
        owner.detach("other");
        assert!(
            watch.join().unwrap() > version,
            "a change answers the watch"
        );
        owner.view("view", 0, 0, false, &|_| Vec::new()).unwrap();
        assert_eq!(owner.builds(), builds + 1);
    }
    #[test]
    fn an_idle_settle_answers_the_log_range_it_wrote() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let owner = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        let base = Settings {
            name: None,
            profile: cfg.name.clone(),
            effort: None,
            environment: None,
        };
        {
            let (mut writer, _) = session::Session::open(&owner.path).unwrap();
            writer
                .start(
                    lh_core::record::Header {
                        environment: cfg.profile.environment.clone(),
                        created_ms: 0,
                    },
                    lh_host::config::frame(&cfg, &[]),
                )
                .unwrap();
            writer.append(Record::Settings(base.clone())).unwrap();
        }
        let before = log_len(&owner.path);
        let renamed = Settings {
            name: Some("renamed".into()),
            ..base.clone()
        };
        let written = owner.settle(None, Some(&base), &renamed, None).unwrap();
        assert_eq!(written, Some((before, log_len(&owner.path))));
        assert!(before < log_len(&owner.path));
    }
    #[test]
    fn each_view_reads_how_its_own_run_ended() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let cfg = config_at(tmp.path(), &peer.url);
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("first", None).unwrap();
        session.attach("second", None).unwrap();
        let mine = admit(
            &session,
            "first",
            1,
            Task::Prompt("first run".into()),
            Some(0),
            false,
            None,
            &launch,
        )
        .unwrap();
        finished(&session, "first");
        let seen = lock(&session.state).log_end;
        let theirs = admit(
            &session,
            "second",
            2,
            Task::Prompt("second run".into()),
            seen,
            false,
            None,
            &launch,
        )
        .unwrap();
        finished(&session, "second");
        let first = session.status("first", 0, 0, false).unwrap();
        assert_eq!(first.failure.unwrap().run, theirs.run);
        assert_eq!(
            first.ended.unwrap().run,
            mine.run,
            "another view's later run never hides this view's end"
        );
        let second = session.status("second", 0, 0, false).unwrap();
        assert_eq!(second.ended.unwrap().run, theirs.run);
        assert_eq!(peer.finish().len(), 2);
    }
    #[test]
    fn a_stalled_append_blocks_neither_status_nor_maintenance() {
        let tmp = tempdir();
        let (owner, clock) = warming_owner(tmp.path());
        owner.attach("view", None).unwrap();
        let (began, release) = session::fault::stall(&owner.path, "warm");
        let record = warm(&clock, 1);
        owner.warming.pend(vec![record.clone()]);
        let stalled = owner.clone();
        let appending = thread::spawn(move || stalled.maintain());
        began
            .recv_timeout(HANG)
            .expect("the append reached its sync");
        let started = Instant::now();
        for _ in 0..100 {
            let status = owner.status("view", 0, 0, false).unwrap();
            assert!(status.busy.is_none());
            owner.maintain();
        }
        assert!(started.elapsed() < HANG, "status waited on the append");
        drop(release);
        appending.join().unwrap();
        let bytes = fs::metadata(owner.path.join(LOG)).unwrap().len();
        assert_eq!(lock(&owner.state).log_end, Some(bytes));
        let history = session::history(&owner.path, &lh_host::cancel::Flag::new(false)).unwrap();
        assert_eq!(history.warm_requests, 1, "appended once");
    }
    #[test]
    fn a_worker_panic_in_one_session_leaves_the_other_running_and_reports_uncertainty() {
        let tmp = tempdir();
        let panicking = Peer::start(vec![response(&chat(Some(json!([lh_testkit::call(
            0,
            "unwind",
            "printf never-executed"
        )]))))]);
        let running = Peer::start(vec![response(&chat(None))]);
        let session = |name: &str| {
            Session::new(
                tmp.path().join(name),
                tmp.path().join("sessions"),
                Clock::test(None),
            )
        };
        let (failing, other) = (session("failing"), session("other"));
        failing.attach("view", None).unwrap();
        other.attach("view", None).unwrap();
        lock(&failing.state).busy = Some(9);
        let mut run = failing.target(9, Some(0));
        run.output = Arc::new(|_| panic!("engine output unwind"));
        run.handle = control::Handle::new(&run.output);
        let cfg = config_at(tmp.path(), &panicking.url);
        let worker = failing.clone();
        let unwinding = thread::spawn(move || {
            worker.work(
                cfg,
                Task::Prompt("unwind".into()),
                None,
                run,
                true,
                None,
                NativeHost::default(),
            )
        });
        let other_config = tmp.path().join("other-config");
        fs::create_dir(&other_config).unwrap();
        let launch = Launch::capture(&config_at(&other_config, &running.url)).unwrap();
        admit(
            &other,
            "view",
            1,
            Task::Prompt("go on".into()),
            Some(0),
            true,
            None,
            &launch,
        )
        .unwrap();
        unwinding.join().unwrap();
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
        assert!(
            lock(&failing.log)
                .as_ref()
                .is_some_and(|host| host.session.is_none()),
            "the next run reopens"
        );
        assert!(
            lock(&other.log)
                .as_ref()
                .is_some_and(|host| host.session.is_some())
        );
        assert_eq!(panicking.finish().len(), 1);
        assert_eq!(running.finish().len(), 1);
    }
    fn finished(session: &Session, client: &str) -> Update {
        let end = Instant::now() + HANG;
        loop {
            let update = poll(session, client, 0, 0).unwrap();
            if update.busy.is_none() {
                // Idle publication precedes the worker releasing machine.
                // Drive maintenance only after that critical section ends.
                drop(lock(&session.machine));
                return poll(session, client, 0, 0).unwrap();
            }
            assert!(Instant::now() < end, "turn did not finish");
            thread::yield_now();
        }
    }
    fn prompt(id: u64, text: &str) -> Prompt {
        Prompt {
            receipt: Receipt {
                client: format!("client-{id}"),
                id,
                run: 1,
                queued: true,
            },
            text: text.into(),
            parent: false,
        }
    }
    fn agent(index: usize, id: &str, arguments: serde_json::Value) -> serde_json::Value {
        json!({"index":index,"id":id,"type":"function","function":{"name":"agent","arguments":arguments.to_string()}})
    }
    fn delegate(name: &str, profile: &str) -> Vec<u8> {
        response(&chat(Some(json!([
            agent(
                0,
                "send",
                json!({"name":name,"profile":profile,"prompt":"delegated prompt"})
            ),
            agent(1, "wait", json!({"wait":[name]})),
        ]))))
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
        let mut cfg = Config::load(&config, None).unwrap();
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        cfg
    }
    fn question(registry: &Registry, session: &Session, view: &str) -> Question {
        let end = Instant::now() + HANG;
        loop {
            registry.maintain();
            let update = tree_poll(registry, session, view, 0, 0).unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                return question;
            }
            if Instant::now() >= end {
                eprintln!(
                    "DEBUG root busy={:?} questions={:?}",
                    session.busy(),
                    session.questions()
                );
                for child in registry.snapshot() {
                    eprintln!(
                        "DEBUG session {:?} busy={:?} questions={:?}",
                        child.path,
                        child.busy(),
                        child.questions()
                    );
                }
                for path in [
                    &session.path,
                    &session.path.join("agents/c"),
                    &session.path.join("agents/c/agents/g"),
                ] {
                    eprintln!(
                        "DEBUG log {path:?}: {}",
                        std::fs::read_to_string(path.join("conversation.jsonl"))
                            .unwrap_or_default()
                    );
                }
                panic!("linked question was not published");
            }
            thread::yield_now();
        }
    }
    fn tree_finished(registry: &Registry, session: &Session, view: &str) -> Update {
        let end = Instant::now() + HANG;
        loop {
            registry.maintain();
            let update = tree_poll(registry, session, view, 0, 0).unwrap();
            if update.busy.is_none() {
                return update;
            }
            assert!(
                Instant::now() < end,
                "tree did not reach idle (possible maintenance/parent wait deadlock)"
            );
            thread::yield_now();
        }
    }
    #[test]
    fn send_now_restarts_all_input_fifo_with_fresh_control_and_live_parent_work() {
        for outcome in [None, Some(Outcome::Completed)] {
            let tmp = tempdir();
            let session = Session::new(
                tmp.path().join("session"),
                tmp.path().join("sessions"),
                Clock::test(None),
            );
            let mut run = queued_run(&session, &["one", "two", "three"]);
            let old = run.id;
            let stale = run.handle.clone();
            let receipts: Vec<_> = lock(&session.state)
                .queued
                .iter()
                .map(|p| p.receipt.clone())
                .collect();
            let work = Work::new();
            let ended = Arc::new(AtomicU64::new(0));
            let notify = ended.clone();
            let servers = lock(&session.machine).servers.as_ref().unwrap().clone();
            lock(&session.machine).pin = Some(Pin {
                work: work.clone(),
                link: Link {
                    parent: None,
                    label: "child".into(),
                    flag: Arc::new(lh_host::cancel::Flag::new(false)),
                },
                on_end: Arc::new(move || {
                    notify.fetch_add(1, Ordering::Relaxed);
                }),
            });
            assert!(session.send_now(old));
            assert!(!session.send_now(old), "intent cannot be accepted twice");
            assert!(stale.stopped());
            assert_eq!(lock(&session.machine).queue.claim(), None);
            let error = outcome.is_none().then_some("Cancelled");
            let next = finish_run(&session, &mut run, true, outcome, error);
            assert_eq!(next.as_deref(), Some("one"));
            assert_ne!(run.id, old);
            assert!(
                work.running(),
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
                assert_eq!(machine.queue.claim().as_deref(), Some("two"));
                // take/reset is also exercised on the next finish after an
                // unfinished claim; admission metadata owns recovery.
                let state = lock(&session.state);
                assert_eq!(state.send_now, None);
                let pending: Vec<_> = state
                    .initial
                    .iter()
                    .chain(state.queued.iter())
                    .map(|p| p.receipt.clone())
                    .collect();
                assert_eq!(pending, receipts);
            }
            assert_eq!(
                finish_run(&session, &mut run, true, None, Some("Cancelled")),
                None
            );
            assert_eq!(ended.load(Ordering::Relaxed), 1);
            assert!(!work.running());
            let state = lock(&session.state);
            assert_eq!(
                state
                    .returned
                    .iter()
                    .map(|p| p.prompt.text.as_str())
                    .collect::<Vec<_>>(),
                ["one", "two", "three"]
            );
        }
    }

    #[test]
    fn send_now_preserves_pending_initial_fifo_identity_and_parent_delivery_cutoff() {
        for (parent, outcome) in [
            (false, None),
            (true, None),
            (false, Some(Outcome::Completed)),
            (true, Some(Outcome::Completed)),
        ] {
            let tmp = tempdir();
            let session = Session::new(
                tmp.path().join("session"),
                tmp.path().join("sessions"),
                Clock::test(None),
            );
            let mut run = queued_run(&session, &["original initial", "queued two"]);
            let _idle_on_panic = SyntheticIdleOnPanic(&session);
            let mut initial = prompt(run.id, "original initial");
            initial.receipt.run = run.id;
            initial.receipt.queued = false;
            initial.parent = parent;
            initial.receipt.client = if parent { "parent" } else { "view" }.into();
            let receipt = initial.receipt.clone();
            let queued: Vec<_> = lock(&session.state)
                .queued
                .iter()
                .map(|prompt| prompt.receipt.clone())
                .collect();
            let work = Work::new();
            let ended = Arc::new(AtomicU64::new(0));
            let notify = ended.clone();
            let link = Link {
                parent: None,
                label: "child".into(),
                flag: Arc::new(lh_host::cancel::Flag::new(false)),
            };
            lock(&session.machine).pin = Some(Pin {
                work: work.clone(),
                link: link.clone(),
                on_end: Arc::new(move || {
                    notify.fetch_add(1, Ordering::Relaxed);
                }),
            });
            {
                let mut state = lock(&session.state);
                state.initial = Some(initial);
                state.work = Some(work.clone());
                state.link = Some(link);
                state.pinned = true;
            }
            assert!(
                session.send_now(run.id),
                "an ordinary pending initial is eligible"
            );
            let previous = run.id;
            let next = finish_run(
                &session,
                &mut run,
                true,
                outcome,
                outcome.is_none().then_some("Cancelled"),
            );
            assert_eq!(next.as_deref(), Some("original initial"));
            assert_ne!(run.id, previous);
            assert!(work.running());
            assert_eq!(work.parent_end(), None);
            assert_eq!(ended.load(Ordering::Relaxed), 0);
            {
                let state = lock(&session.state);
                let initial = state.initial.as_ref().unwrap();
                assert_eq!(initial.receipt, receipt);
                assert_eq!(initial.parent, parent);
                assert_eq!(
                    state
                        .queued
                        .iter()
                        .map(|prompt| prompt.receipt.clone())
                        .collect::<Vec<_>>(),
                    queued
                );
                assert_eq!(state.restarted, Some(run.id));
            }
            assert!(
                !session.send_now(run.id),
                "double Enter must not cancel undelivered initial"
            );
            assert!(!run.handle.stopped());
            let queue = lock(&session.machine).queue.clone();
            assert!(
                queue.take_deferred(),
                "forced follow-up skips pre-prompt compaction once"
            );
            assert!(!queue.take_deferred());
            fs::create_dir(&session.path).unwrap();
            for (index, text) in ["original initial", "original initial", "queued two"]
                .into_iter()
                .enumerate()
            {
                if index != 0 {
                    assert_eq!(queue.claim().as_deref(), Some(text));
                }
                let bytes = 13 * (index + 1);
                fs::write(session.path.join(LOG), vec![b'x'; bytes]).unwrap();
                lock(&session.state)
                    .event(
                        Event::Record(Record::Message {
                            message: Message::text(Role::User, text.into()),
                        }),
                        log_len(&session.path),
                    )
                    .unwrap();
                if index != 0 {
                    queue.pop();
                }
                assert_eq!(
                    work.parent_end(),
                    parent.then_some(13),
                    "only the preserved parent's first delivery publishes its exact cutoff"
                );
            }
            assert_eq!(
                finish_run(&session, &mut run, true, Some(Outcome::Completed), None),
                None
            );
            assert_eq!(work.outcome().unwrap().unwrap(), Outcome::Completed);
            assert_eq!(ended.load(Ordering::Relaxed), 1);
            let state = lock(&session.state);
            assert!(state.initial.is_none());
            assert!(state.queued.is_empty());
            assert!(state.returned.is_empty());
            assert_eq!(state.restarted, None);
            assert!(!queue.take_deferred());
        }
    }

    #[test]
    fn failed_forced_followup_setup_returns_only_view_input_not_parent_initial() {
        for parent in [false, true] {
            let tmp = tempdir();
            let session = Session::new(
                tmp.path().join("session"),
                tmp.path().join("sessions"),
                Clock::test(None),
            );
            session.attach("view", None).unwrap();
            let mut run = queued_run(&session, &["queued one", "queued two"]);
            let _idle_on_panic = SyntheticIdleOnPanic(&session);
            let mut initial = prompt(run.id, "original initial");
            initial.receipt.run = run.id;
            initial.receipt.queued = false;
            initial.parent = parent;
            initial.receipt.client = if parent { "parent" } else { "view" }.into();
            lock(&session.state).initial = Some(initial);
            assert!(session.send_now(run.id));
            session.run_limit.store(true, Ordering::Relaxed);
            let next = finish_run(&session, &mut run, true, None, Some("Cancelled"));
            if next.is_some() {
                session.stop(run.id);
                assert_eq!(
                    finish_run(&session, &mut run, false, None, Some("Cancelled")),
                    None
                );
            }
            assert_eq!(next, None);
            let update = poll(&session, "view", 0, 0).unwrap();
            let texts: Vec<_> = update
                .returned
                .iter()
                .map(|prompt| prompt.text.as_str())
                .collect();
            let expected = if parent {
                vec!["queued one", "queued two"]
            } else {
                vec!["original initial", "queued one", "queued two"]
            };
            assert_eq!(texts, expected);
            assert!(
                update
                    .returned
                    .iter()
                    .all(|prompt| prompt.receipt.client != "parent")
            );
            assert_eq!(update.busy, None);
            assert_eq!(lock(&session.state).restarted, None);
            assert!(!lock(&session.machine).queue.take_deferred());
        }
    }

    #[test]
    fn ordinary_completed_followup_never_retries_parent_initial_or_defers_compaction() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        let mut run = queued_run(&session, &["queued input"]);
        let _idle_on_panic = SyntheticIdleOnPanic(&session);
        let mut initial = prompt(run.id, "undelivered parent initial");
        initial.receipt.client = "parent".into();
        initial.receipt.run = run.id;
        initial.receipt.queued = false;
        initial.parent = true;
        {
            let mut state = lock(&session.state);
            state.initial = Some(initial);
            state.restarted = Some(run.id);
        }
        let queue = lock(&session.machine).queue.clone();
        queue.defer_compaction();
        let next = finish_run(&session, &mut run, true, Some(Outcome::Completed), None);
        assert_eq!(next.as_deref(), Some("queued input"));
        assert_eq!(lock(&session.state).restarted, None);
        assert!(!queue.take_deferred());
        assert!(!lock(&session.state).initial.as_ref().unwrap().parent);
        assert_eq!(
            finish_run(&session, &mut run, false, None, Some("Cancelled")),
            None
        );
        let state = lock(&session.state);
        assert_eq!(state.returned.len(), 1);
        assert_eq!(state.returned[0].prompt.text, "queued input");
    }

    #[test]
    fn send_now_refuses_empty_restarted_initial_stale_and_already_delivering_runs() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        let mut run = queued_run(&session, &[]);
        assert!(!session.send_now(run.id));
        {
            let machine = lock(&session.machine);
            machine.queue.push("waiting").unwrap();
            lock(&session.state).queued.push_back(prompt(1, "waiting"));
        }
        assert!(!session.send_now(run.id + 1));
        for parent in [false, true] {
            let mut initial = prompt(2, "initial still undelivered");
            initial.parent = parent;
            {
                let mut state = lock(&session.state);
                state.initial = Some(initial);
                state.restarted = Some(run.id);
            }
            assert!(!session.send_now(run.id));
            let mut state = lock(&session.state);
            state.initial = None;
            state.restarted = None;
        }
        let queue = lock(&session.machine).queue.clone();
        assert_eq!(queue.claim().as_deref(), Some("waiting"));
        assert!(!session.send_now(run.id));
        assert!(
            !run.handle.stopped(),
            "already delivering is a harmless no-op"
        );
        assert_eq!(lock(&session.state).send_now, None);
        assert_eq!(
            finish_run(&session, &mut run, false, None, Some("Cancelled")),
            None
        );
        assert!(!session.send_now(run.id), "idle is not a force-send target");
        queue.push("next run").unwrap();
        assert!(
            queue.close_for_send(),
            "finish must reopen an unfinished claim"
        );
        assert_eq!(queue.take(), ["next run"]);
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
            let session = Session::new(
                tmp.path().join("session"),
                tmp.path().join("sessions"),
                Clock::test(None),
            );
            let mut run = queued_run(&session, &["waiting"]);
            let work = Work::new();
            let parent = Arc::new(lh_host::cancel::Flag::new(false));
            lock(&session.machine).pin = Some(Pin {
                work: work.clone(),
                link: Link {
                    parent: None,
                    label: "child".into(),
                    flag: parent.clone(),
                },
                on_end: Arc::new(|| {}),
            });
            match reason {
                "stopped" => run.handle.stop(),
                "shutdown" => session.interrupt(),
                "parent-link" => parent.store(true, Ordering::Release),
                "parent-work" => work.stop(),
                "intent" => lock(&session.state).send_now = Some(run.id),
                "no-handle" => lock(&session.state).handle = None,
                _ => unreachable!(),
            }
            assert!(!session.send_now(run.id), "{reason}");
            assert_eq!(
                lock(&session.machine).queue.claim().as_deref(),
                Some("waiting"),
                "a refusal must not close the queue: {reason}"
            );
            assert_eq!(
                run.handle.stopped(),
                matches!(reason, "stopped" | "shutdown")
            );
            assert_eq!(
                finish_run(&session, &mut run, false, None, Some("Cancelled")),
                None
            );
        }
    }

    #[test]
    fn registry_send_now_is_session_local_and_cancels_only_captured_descendant_work() {
        let tmp = tempdir();
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let root = registry.session(&tmp.path().join("root")).unwrap();
        let child = registry.session(&tmp.path().join("child")).unwrap();
        let grand = registry.session(&tmp.path().join("grand")).unwrap();
        let other = registry.session(&tmp.path().join("other")).unwrap();
        let mut root_run = queued_run(&root, &["root waiting"]);
        let mut child_run = queued_run(&child, &["child waiting"]);
        let mut grand_run = queued_run(&grand, &["grand waiting"]);
        let mut other_run = queued_run(&other, &["independent waiting"]);
        let mut works = Vec::new();
        for (owner, parent, parent_run) in
            [(&child, &root, root_run.id), (&grand, &child, child_run.id)]
        {
            let work = Work::new();
            let link = Link {
                parent: Some(Parent {
                    path: parent.path.clone(),
                    run: parent_run,
                }),
                label: "linked".into(),
                flag: Arc::new(lh_host::cancel::Flag::new(false)),
            };
            lock(&owner.machine).pin = Some(Pin {
                work: work.clone(),
                link: link.clone(),
                on_end: Arc::new(|| {}),
            });
            let mut state = lock(&owner.state);
            state.work = Some(work.clone());
            state.link = Some(link);
            works.push(work);
        }
        assert!(
            !registry.send_now(&root, child_run.id),
            "must not use child target routing"
        );
        assert!(!child_run.handle.stopped());
        assert!(works.iter().all(|work| !work.flag.load(Ordering::Acquire)));
        assert!(registry.send_now(&root, root_run.id));
        assert!(works.iter().all(|work| work.flag.load(Ordering::Acquire)));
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
            assert_eq!(finish_run(owner, run, false, None, Some("Cancelled")), None);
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
            let session = Session::new(
                tmp.path().join("session"),
                tmp.path().join("sessions"),
                Clock::test(None),
            );
            let mut run = queued_run(&session, &["one", "two"]);
            let work = Work::new();
            let parent = Arc::new(lh_host::cancel::Flag::new(false));
            lock(&session.machine).pin = Some(Pin {
                work: work.clone(),
                link: Link {
                    parent: None,
                    label: "child".into(),
                    flag: parent.clone(),
                },
                on_end: Arc::new(|| {}),
            });
            assert!(session.send_now(run.id), "{reason}");
            let mut recorded = true;
            let mut outcome = None;
            let mut error = Some("Cancelled");
            match reason {
                "stop" | "stop-completed" => {
                    assert!(
                        session.stop(run.id) == Stop::Stopped,
                        "Ctrl-C overrides an already stopped handle"
                    );
                    assert_eq!(lock(&session.state).send_now, None);
                    assert_eq!(
                        session.stop(run.id),
                        Stop::AlreadyStopping,
                        "repeated ordinary stop remains a no-op"
                    );
                }
                "shutdown" | "shutdown-completed" => session.interrupt(),
                "parent-link" => parent.store(true, Ordering::Release),
                "parent-work" => work.stop(),
                "failure" => error = Some("SyntheticFailure"),
                "panic" => {
                    recorded = false;
                    error = Some("RuntimeEngineFailed");
                }
                "unrecorded" => recorded = false,
                "approval" => {
                    outcome = Some(Outcome::ApprovalRequired);
                    error = None;
                }
                _ => unreachable!(),
            }
            if reason.ends_with("-completed") {
                outcome = Some(Outcome::Completed);
                error = None;
            }
            lock(&session.machine).queue.defer_compaction();
            let next = finish_run(&session, &mut run, recorded, outcome, error);
            // Keep a regression bounded even if it accidentally starts a
            // synthetic follow-up which has no worker to finish it.
            if next.is_some() {
                session.stop(run.id);
                assert_eq!(
                    finish_run(&session, &mut run, false, None, Some("Cancelled")),
                    None
                );
            }
            assert_eq!(next, None, "{reason}");
            let state = lock(&session.state);
            assert_eq!(state.busy, None, "{reason}");
            assert_eq!(state.send_now, None, "{reason}");
            assert_eq!(
                state
                    .returned
                    .iter()
                    .map(|p| p.prompt.text.as_str())
                    .collect::<Vec<_>>(),
                ["one", "two"],
                "{reason}"
            );
            if reason == "failure" || reason == "panic" {
                assert_eq!(state.last.as_ref().unwrap().error.as_deref(), error);
            }
            drop(state);
            let queue = lock(&session.machine).queue.clone();
            assert!(
                !queue.take_deferred(),
                "finish must clear deferral: {reason}"
            );
            queue.push("reopened").unwrap();
            assert!(queue.close_for_send(), "{reason}");
            assert_eq!(queue.take(), ["reopened"]);
        }
    }

    #[test]
    fn contended_admission_does_not_block_maintenance_retirement_or_published_poll() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", None).unwrap();
        lock(&session.state)
            .warn("already published".into())
            .unwrap();
        let machine = lock(&session.machine);
        let owner = session.clone();
        let (sent, received) = std::sync::mpsc::sync_channel(1);
        let join = thread::spawn(move || {
            owner.maintain();
            assert!(!owner.retire());
            sent.send(poll(&owner, "view", 0, 0).unwrap()).unwrap();
        });
        // Keep the admission guard held until all three calls return.
        let update = received.recv_timeout(HANG).unwrap();
        assert_eq!(update.busy, None);
        // A warning is memory only: the view reads it from a `Status`, never
        // from a replay of events.
        assert!(
            session
                .status("view", 0, 0, true)
                .unwrap()
                .warnings
                .iter()
                .any(|(_, content)| content == "already published")
        );
        drop(machine);
        join.join().unwrap();
    }
    #[test]
    fn opened_child_and_grandchild_share_actual_work_and_one_routed_approval() {
        let tmp = tempdir();
        let grand_peer = Peer::start(vec![
            response(&chat(Some(json!([lh_testkit::call(
                0,
                "asked",
                "printf never-executed"
            )])))),
            response(&chat(None)),
        ]);
        let child_peer = Peer::start(vec![delegate("g", "grand"), response(&chat(None))]);
        let root_peer = Peer::start(vec![delegate("c", "child"), response(&chat(None))]);
        let cfg = tree_config(tmp.path(), &root_peer.url, &child_peer.url, &grand_peer.url);
        let registry =
            Registry::new(Some(tmp.path().join("sessions")), Clock::test(None), true).unwrap();
        let root = registry.session(&tmp.path().join("sessions/root")).unwrap();
        root.attach("root-view", None).unwrap();
        let accepted = admit(
            &root,
            "root-view",
            1,
            Task::Prompt("start tree".into()),
            Some(0),
            true,
            None,
            &Launch::capture(&cfg).unwrap(),
        )
        .unwrap();
        let asked = question(&registry, &root, "root-view");
        assert_eq!(asked.child.as_deref(), Some("c/g"));
        assert_ne!(asked.run, accepted.run);
        let child = registry.session(&root.path.join("agents/c")).unwrap();
        let grand = registry.session(&child.path.join("agents/g")).unwrap();
        child.attach("child-view", None).unwrap();
        grand.attach("grand-view", None).unwrap();
        let direct = tree_poll(&registry, &grand, "grand-view", 0, 0).unwrap();
        assert_eq!(direct.busy, Some(asked.run));
        assert_eq!(direct.questions.len(), 1);
        assert_eq!(direct.questions[0].id, asked.id);
        assert!(
            direct.questions[0].child.is_none(),
            "question is published in its own session, not the parent"
        );
        assert!(
            lh_testkit::records(&grand.path.join(LOG))
                .iter()
                .any(|record| record["type"] == "message" && record["message"]["role"] == "user")
        );
        let through_child = tree_poll(&registry, &child, "child-view", 0, 0).unwrap();
        assert_eq!(through_child.questions[0].child.as_deref(), Some("g"));
        let mut grand_cfg = Config::load(&cfg.path, Some("grand")).unwrap();
        grand_cfg.variables = cfg.variables.clone();
        let launch = Launch::capture(&grand_cfg).unwrap();
        let queued = admit(
            &grand,
            "grand-view",
            3,
            Task::Prompt("typed\nfull multiline input".into()),
            None,
            true,
            Some(asked.run),
            &launch,
        )
        .unwrap();
        assert!(queued.queued);
        assert_eq!(queued.run, asked.run);
        child.detach("child-view");
        grand.detach("grand-view");
        assert_eq!(
            tree_poll(&registry, &root, "root-view", 0, 0)
                .unwrap()
                .questions
                .len(),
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
        let requests = grand_peer.finish();
        assert_eq!(
            requests.len(),
            2,
            "opening descendants must not duplicate inference"
        );
        let records = lh_testkit::records(&grand.path.join(LOG));
        assert_eq!(
            records
                .iter()
                .filter(|record| record["type"] == "policy" && record["approval"] == "deny")
                .count(),
            1
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record["type"] == "message"
                    && record["message"]["content"] == "typed\nfull multiline input")
                .count(),
            1
        );
        let requests = child_peer.finish();
        assert_eq!(requests.len(), 2);
        let body: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert!(
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == "tool"
                    && message["content"]
                        .as_str()
                        .is_some_and(|text| text.contains("the user sent it 1 message"))),
            "queued messages count even inside one child turn"
        );
        assert_eq!(root_peer.finish().len(), 2);
    }
    #[test]
    fn scripted_tree_never_publishes_questions_and_independent_child_reactivation_is_interactive() {
        let tmp = tempdir();
        let grand_peer = Peer::start(vec![response(&chat(Some(json!([lh_testkit::call(
            0,
            "grand-scripted",
            "printf never-executed"
        )]))))]);
        let child_peer = Peer::start(vec![
            delegate("g", "grand"),
            response(&chat(None)),
            response(&chat(Some(json!([lh_testkit::call(
                0,
                "child-independent",
                "printf never-executed"
            )])))),
            response(&chat(None)),
        ]);
        let root_peer = Peer::start(vec![
            delegate("c", "child"),
            response(&chat(Some(json!([lh_testkit::call(
                0,
                "root-scripted",
                "printf never-executed"
            )])))),
        ]);
        let cfg = tree_config(tmp.path(), &root_peer.url, &child_peer.url, &grand_peer.url);
        let registry =
            Registry::new(Some(tmp.path().join("sessions")), Clock::test(None), true).unwrap();
        let root = registry.session(&tmp.path().join("sessions/root")).unwrap();
        root.attach("script", None).unwrap();
        root.attach("watcher", None).unwrap();
        let child = registry.session(&root.path.join("agents/c")).unwrap();
        let grand = registry.session(&child.path.join("agents/g")).unwrap();
        child.attach("child-view", None).unwrap();
        grand.attach("grand-view", None).unwrap();
        let admission = start_scripted(
            &root,
            "script",
            1,
            Task::Prompt("start noninteractive tree".into()),
            Some(0),
            None,
            &Launch::capture(&cfg).unwrap(),
        )
        .unwrap();
        let end = Instant::now() + HANG;
        loop {
            registry.maintain();
            let update = tree_poll(&registry, &root, "watcher", 0, 0).unwrap();
            assert!(
                update.questions.is_empty(),
                "a scripted descendant asked a view"
            );
            if update.busy.is_none() {
                assert_eq!(update.finished.last().unwrap().run, admission.receipt.run);
                break;
            }
            assert!(Instant::now() < end, "scripted tree did not finish");
            thread::yield_now();
        }
        for session in [&root, &child, &grand] {
            let records = lh_testkit::records(&session.path.join(LOG));
            assert!(
                records
                    .iter()
                    .all(|record| record["type"] != "policy" || record["approval"].is_null()),
                "scripted descendants must never record a manual approval"
            );
            if !Arc::ptr_eq(session, &child) {
                assert!(
                    records
                        .iter()
                        .any(|record| record["type"] == "policy" && record["decision"] == "ask"),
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
        let mut child_cfg = Config::load(&cfg.path, Some("child")).unwrap();
        child_cfg.variables = cfg.variables.clone();
        let independent = admit(
            &child,
            "child-view",
            2,
            Task::Prompt("independent interactive work".into()),
            None,
            true,
            None,
            &Launch::capture(&child_cfg).unwrap(),
        )
        .unwrap();
        let asked = question(&registry, &child, "child-view");
        assert_eq!(asked.run, independent.run);
        assert_eq!(asked.tool_call_id, "child-independent");
        assert!(
            child
                .questions()
                .iter()
                .any(|question| question.run == independent.run && question.id == asked.id),
            "independent child work must publish an answerable question"
        );
        assert!(registry.stop(&root, admission.receipt.run) != Stop::Stopped);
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
            let peer = Peer::start(vec![
                response(&chat(Some(json!([lh_testkit::call(
                    0,
                    "asked",
                    "printf never-executed"
                )])))),
                response(&chat(None)),
            ]);
            let cfg = config_at(tmp.path(), &peer.url);
            let launch = Launch::capture(&cfg).unwrap();
            let registry =
                Registry::new(Some(tmp.path().join("sessions")), Clock::test(None), true).unwrap();
            lh_host::file::create_dir(&tmp.path().join("sessions/parent/agents")).unwrap();
            let child = registry
                .session(&tmp.path().join("sessions/parent/agents/c"))
                .unwrap();
            child.attach("view", None).unwrap();
            assert_eq!(child.busy(), None);
            let link = Arc::new(lh_host::cancel::Flag::new(false));
            let send = || {
                registry.spawn(None)(ChildStart {
                    cfg: cfg.clone(),
                    interactive: true,
                    path: child.path.clone(),
                    task: Task::Prompt("parent prompt".into()),
                    origin: None,
                    label: "c".into(),
                    link: link.clone(),
                    on_end: Arc::new(|| {}),
                })
            };
            let work = if parent_first {
                Some(send().unwrap())
            } else {
                admit(
                    &child,
                    "view",
                    1,
                    Task::Prompt("independent prompt".into()),
                    Some(0),
                    true,
                    None,
                    &launch,
                )
                .unwrap();
                None
            };
            let asked = question(&registry, &child, "view");
            assert_eq!(send().err().unwrap().name(), "SessionBusy");
            // A stale explicit run is not retargeted, even for normal submit.
            assert_eq!(
                admit(
                    &child,
                    "view",
                    2,
                    Task::Prompt("stale".into()),
                    None,
                    true,
                    Some(asked.run - 1),
                    &launch
                )
                .unwrap_err()
                .name(),
                "RuntimeChanged"
            );
            // An idle-only start also must not become a queued prompt.
            assert_eq!(
                admit(
                    &child,
                    "view",
                    3,
                    Task::Prompt("start only".into()),
                    None,
                    false,
                    None,
                    &launch
                )
                .unwrap_err()
                .name(),
                "RuntimeChanged"
            );
            assert_eq!(
                admit(
                    &child,
                    "view",
                    4,
                    Task::Prompt("typed after idle snapshot".into()),
                    Some(0),
                    true,
                    None,
                    &launch,
                )
                .unwrap_err()
                .name(),
                "RuntimeChanged"
            );
            assert!(poll(&child, "view", 0, 0).unwrap().pending.is_empty());
            let receipt = admit(
                &child,
                "view",
                5,
                Task::Prompt("typed after observing current run".into()),
                None,
                true,
                Some(asked.run),
                &launch,
            )
            .unwrap();
            assert!(receipt.queued);
            assert_eq!(receipt.run, asked.run);
            assert!(registry.answer(&child, asked.run, asked.id, Approval::Deny));
            tree_finished(&registry, &child, "view");
            if let Some(work) = work {
                assert_eq!(work.outcome().unwrap().unwrap(), Outcome::Completed);
            }
            let records = lh_testkit::records(&child.path.join(LOG));
            for (text, count) in [
                ("parent prompt", usize::from(parent_first)),
                ("independent prompt", usize::from(!parent_first)),
                ("typed after idle snapshot", 0),
                ("typed after observing current run", 1),
            ] {
                assert_eq!(
                    records
                        .iter()
                        .filter(|record| record["type"] == "message"
                            && record["message"]["content"] == text)
                        .count(),
                    count
                );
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
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", None).unwrap();

        {
            let mut state = lock(&session.state);
            state.busy = Some(7);
            let end = Completion {
                done: None,
                diagnostic: None,
                recorded: false,
                outcome: Some(Outcome::Completed),
                error: None,
                seen: None,
            };
            drop(state);
            finish_fixture(&session, end, true);
        }
        assert_eq!(
            admit(
                &session,
                "view",
                1,
                Task::Prompt("never retarget".into()),
                Some(0),
                true,
                Some(7),
                &launch,
            )
            .unwrap_err()
            .name(),
            "RuntimeChanged"
        );
        assert_eq!(session.busy(), None);
        assert!(!session.path.exists());
        assert!(poll(&session, "view", 0, 0).unwrap().pending.is_empty());
    }
    #[test]
    fn parent_cancel_advances_no_view_children_without_joining_a_waiting_parent() {
        let tmp = tempdir();
        let child_peer = Peer::start(vec![response(&chat(Some(json!([lh_testkit::call(
            0,
            "asked",
            "printf never-executed"
        )]))))]);
        let root_peer = Peer::start(vec![delegate("c", "child")]);
        let cfg = tree_config(tmp.path(), &root_peer.url, &child_peer.url, &child_peer.url);
        let registry =
            Registry::new(Some(tmp.path().join("sessions")), Clock::test(None), true).unwrap();
        let root = registry.session(&tmp.path().join("sessions/root")).unwrap();
        root.attach("root-view", None).unwrap();
        let accepted = admit(
            &root,
            "root-view",
            1,
            Task::Prompt("start child".into()),
            Some(0),
            true,
            None,
            &Launch::capture(&cfg).unwrap(),
        )
        .unwrap();
        let asked = question(&registry, &root, "root-view");
        let child = registry.session(&root.path.join("agents/c")).unwrap();
        child.attach("child-view", None).unwrap();
        let mut child_cfg = Config::load(&cfg.path, Some("child")).unwrap();
        child_cfg.variables = cfg.variables.clone();
        admit(
            &child,
            "child-view",
            1,
            Task::Prompt("queued but not executed".into()),
            None,
            true,
            Some(asked.run),
            &Launch::capture(&child_cfg).unwrap(),
        )
        .unwrap();
        child.detach("child-view");
        assert_eq!(registry.stop(&root, accepted.run), Stop::Stopped);
        // Direct child actions also close immediately, before maintenance
        // has had a chance to stop its exact engine.
        assert!(!registry.answer(&child, asked.run, asked.id, Approval::AllowOnce));
        assert_eq!(
            admit(
                &child,
                "child-view",
                2,
                Task::Prompt("too late".into()),
                None,
                true,
                Some(asked.run),
                &Launch::capture(&child_cfg).unwrap()
            )
            .unwrap_err()
            .name(),
            "RuntimeStopping"
        );
        // Simulate a routed answer that already passed the registry check,
        // then waited on the child's machine lock until cancellation won.
        let answered_after_cancel = child.answer(asked.run, asked.id, Approval::Deny);
        let ended = tree_finished(&registry, &root, "root-view");
        assert!(!answered_after_cancel);
        assert_eq!(
            ended.finished.last().unwrap().error.as_deref(),
            Some("Cancelled")
        );
        assert_eq!(child.busy(), None);
        assert!(!registry.answer(&root, asked.run, asked.id, Approval::AllowOnce));
        child.attach("recover", None).unwrap();
        let returned = poll(&child, "recover", 0, 0).unwrap();
        assert_eq!(returned.returned.len(), 1);
        assert_eq!(returned.returned[0].text, "queued but not executed");
        assert_eq!(root_peer.finish().len(), 1);
        assert_eq!(child_peer.finish().len(), 1);
    }
    #[test]
    fn idle_direct_child_work_is_unlinked_and_old_parent_cancellation_cannot_retarget_it() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(None)),
            response(&chat(Some(json!([lh_testkit::call(
                0,
                "independent",
                "printf never-executed"
            )])))),
            response(&chat(None)),
        ]);
        let cfg = config_at(tmp.path(), &peer.url);
        let registry =
            Registry::new(Some(tmp.path().join("sessions")), Clock::test(None), true).unwrap();
        lh_host::file::create_dir(&tmp.path().join("sessions/parent/agents")).unwrap();
        let child = registry
            .session(&tmp.path().join("sessions/parent/agents/c"))
            .unwrap();
        let link = Arc::new(lh_host::cancel::Flag::new(false));
        let work = registry.spawn(None)(ChildStart {
            cfg: cfg.clone(),
            interactive: true,
            path: child.path.clone(),
            task: Task::Prompt("parent prompt".into()),
            origin: None,
            label: "c".into(),
            link: link.clone(),
            on_end: Arc::new(|| {}),
        })
        .unwrap();
        child.attach("view", None).unwrap();
        tree_finished(&registry, &child, "view");
        assert_eq!(work.outcome().unwrap().unwrap(), Outcome::Completed);
        let independent = admit(
            &child,
            "view",
            2,
            Task::Prompt("independent prompt".into()),
            None,
            true,
            None,
            &Launch::capture(&cfg).unwrap(),
        )
        .unwrap();
        let asked = question(&registry, &child, "view");
        link.store(true, Ordering::Release);
        work.stop();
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
        let registry =
            Registry::new(Some(tmp.path().join("sessions")), Clock::test(None), true).unwrap();
        lh_host::file::create_dir(&tmp.path().join("sessions/parent/agents")).unwrap();
        let child = registry
            .session(&tmp.path().join("sessions/parent/agents/c"))
            .unwrap();
        let servers = Arc::downgrade(lock(&child.machine).servers.as_ref().unwrap());
        let work = Work::new();
        let flag = Arc::new(lh_host::cancel::Flag::new(false));
        let link = Link {
            parent: None,
            label: "c".into(),
            flag: flag.clone(),
        };
        let (sender, received) = std::sync::mpsc::channel();
        {
            let mut machine = lock(&child.machine);
            machine.cfg = Some(cfg);
            let run = next_run().unwrap();
            machine.queue.push("late typed message").unwrap();
            machine.pin = Some(Pin {
                work: work.clone(),
                link: link.clone(),
                on_end: Arc::new(move || {
                    let _ = sender.send(());
                }),
            });
            let mut state = lock(&child.state);
            state.busy = Some(run);
            state.pinned = true;
            state.work = Some(work.clone());
            state.link = Some(link);
            state.queued.push_back(prompt(1, "late typed message"));
            let end = Completion {
                done: None,
                diagnostic: None,
                recorded: true,
                outcome: Some(Outcome::Completed),
                error: None,
                seen: Some(0),
            };
            drop(state);
            drop(machine);
            finish_fixture(&child, end, true);
        }
        registry.maintain();
        assert!(
            work.running(),
            "one run ending is not the child session's idle boundary"
        );
        assert!(child.busy().is_some());
        child.attach("view", None).unwrap();
        tree_finished(&registry, &child, "view");
        registry.maintain();
        assert_eq!(work.outcome().unwrap().unwrap(), Outcome::Completed);
        received.recv_timeout(HANG).unwrap();
        assert_eq!(received.try_iter().count(), 0, "exactly one end callback");
        child.detach("view");
        drop(child);
        registry.maintain();
        assert!(
            servers.upgrade().is_some(),
            "idle linked MCP ownership survives losing every child view"
        );
        flag.store(true, Ordering::Release);
        let end = Instant::now() + HANG;
        while servers.upgrade().is_some() {
            registry.maintain();
            registry.reaper.drain();
            assert!(
                Instant::now() < end,
                "idle worker did not release linked MCP ownership"
            );
            thread::yield_now();
        }
        assert!(
            servers.upgrade().is_none(),
            "parent end releases the idle pin and MCP ownership"
        );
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
        session.attach("view", None).unwrap();
        lock(&session.machine).variables = Some(old_variables.clone());
        let servers = lock(&session.machine).servers.as_ref().unwrap().clone();
        let received = tmp.path().join("mcp-received");
        let command = lh_testkit::mcp_command(
            "turn::tools::tests::environment_server",
            &received,
            &tmp.path().join("clock"),
            "2025-06-18",
        );
        let launch = lh_host::mcp::Launch {
            program: Path::new(&command[0]),
            args: &command[1..],
            environment: [
                "HOME",
                "XDG_CONFIG_HOME",
                "XDG_STATE_HOME",
                "XDG_CACHE_HOME",
            ]
            .into_iter()
            .map(|name| (name.into(), tmp.path().as_os_str().to_owned()))
            .collect(),
            directory: None,
            logs: None,
        };
        let flag = lh_host::cancel::Flag::new(false);
        let until = (clock.now() + std::time::Duration::from_secs(60), &flag);
        assert!(
            !servers
                .tools("kept", &launch, false, until)
                .unwrap()
                .is_empty()
        );
        let (entered, release) = reaper.pause();
        reaper
            .try_retire(&Arc::new(Servers::new(clock.clone())))
            .unwrap();
        entered.recv_timeout(HANG).unwrap();
        for _ in 1..32 {
            reaper
                .try_retire(&Arc::new(Servers::new(clock.clone())))
                .unwrap();
        }
        cfg.variables = Arc::new(Variables::new(vec![(
            "NEW_LAUNCH".into(),
            "changed".into(),
        )]));
        assert_eq!(
            admit(
                &session,
                "view",
                1,
                Task::Prompt("must refuse".into()),
                Some(0),
                true,
                None,
                &Launch::capture(&cfg).unwrap()
            )
            .unwrap_err()
            .name(),
            "RuntimeResourceLimit"
        );
        {
            let machine = lock(&session.machine);
            assert!(Arc::ptr_eq(machine.servers.as_ref().unwrap(), &servers));
            assert!(Arc::ptr_eq(
                machine.variables.as_ref().unwrap(),
                &old_variables
            ));
        }
        assert!(session.busy().is_none());
        let answer = servers
            .call("kept", &launch, ("echo", &serde_json::Map::new()), until)
            .unwrap();
        assert_eq!(answer["content"][0]["text"], "{}");
        assert_eq!(
            lh_testkit::records(&received)
                .iter()
                .filter(|message| message["method"] == "initialize")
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
        let child_peer = Peer::start(vec![response(&chat(Some(json!([lh_testkit::call(
            0,
            "asked",
            "printf never-executed"
        )]))))]);
        let root_peer = Peer::start(vec![delegate("c", "child"), response(&chat(None))]);
        let cfg = tree_config(tmp.path(), &root_peer.url, &child_peer.url, &child_peer.url);
        let clock = Clock::test(None);
        let host = crate::runtime::Host::new(None, clock.clone()).unwrap();
        let servers = Servers::new(clock.clone());
        let mut emit = |_| Ok(());
        let mut sink = crate::turn::Sink {
            faulted: false,
            origin: None,
            spawn: host.spawn(),
            live: None,
            incarnation: None,
            wake: None,
            run: 0,
            emit: &mut emit,
            approve: None,
            servers: &servers,
            sessions: None,
            queued: None,
            seen: None,
            done_at: None,
            end: None,
        };
        let path = tmp.path().join("parent");
        let outcome = crate::turn::run(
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
        assert!(
            lh_testkit::records(&path.join("agents/c/conversation.jsonl"))
                .iter()
                .any(|record| record["type"] == "done" && record["outcome"] == "approval_required")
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
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", None).unwrap();
        admit(
            &session,
            "view",
            1,
            Task::Prompt("baseline".into()),
            Some(0),
            true,
            None,
            &launch,
        )
        .unwrap();
        let completed = finished(&session, "view");
        assert_eq!(completed.finished.len(), 1);
        assert!(completed.finished[0].recorded);
        assert_eq!(completed.finished[0].outcome, Some(Outcome::Completed));
        assert!(
            lh_testkit::records(&session.path.join(LOG))
                .iter()
                .any(|record| record["type"] == "done")
        );
        let before = fs::read(session.path.join(LOG)).unwrap();
        let cutoff = completed.log_end.unwrap();
        assert_eq!(cutoff, before.len() as u64);
        let mut finished_cursor = completed.finished_cursor;
        for (index, error) in ["SessionChanged", "SessionBusy"].into_iter().enumerate() {
            let writer = (error == "SessionBusy")
                .then(|| session::Session::existing(&session.path).unwrap());
            let seen = Some(if writer.is_some() { cutoff } else { cutoff - 1 });
            let text = format!("refused-{index}\ncomplete input");
            let receipt = admit(
                &session,
                "view",
                index as u64 + 2,
                Task::Prompt(text.clone()),
                seen,
                true,
                None,
                &launch,
            )
            .unwrap();
            let end = Instant::now() + HANG;
            let update = loop {
                let update = poll(&session, "view", finished_cursor, 0).unwrap();
                if update.busy.is_none() {
                    break update;
                }
                assert!(Instant::now() < end, "preflight refusal did not finish");
                thread::yield_now();
            };
            assert_eq!(update.finished.len(), 1);
            let failed = &update.finished[0];
            assert_eq!(failed.run, receipt.run);
            assert!(!failed.recorded);
            assert_eq!(failed.outcome, None);
            assert_eq!(failed.error.as_deref(), Some(error));
            assert_eq!(failed.log_end, Some(cutoff));
            assert_eq!(update.log_end, Some(cutoff));
            assert_eq!(fs::read(session.path.join(LOG)).unwrap(), before);
            assert_eq!(update.returned.len(), 1);
            assert_eq!(update.returned[0].receipt, receipt);
            assert_eq!(update.returned[0].text, text);
            session
                .acknowledge("view", update.returned[0].sequence)
                .unwrap();
            finished_cursor = update.finished_cursor;
            drop(writer);
        }
        assert_eq!(
            peer.finish().len(),
            1,
            "preflight errors must not request inference"
        );
    }
    #[test]
    fn scripted_fence_uses_complete_end_before_successful_current_version_torn_tail_repair() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let cfg = config_at(tmp.path(), &peer.url);
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("script", None).unwrap();
        admit(
            &session,
            "script",
            1,
            Task::Prompt("prior run".into()),
            Some(0),
            false,
            None,
            &launch,
        )
        .unwrap();
        let prior = finished(&session, "script");
        assert_eq!(prior.finished[0].outcome, Some(Outcome::Completed));
        let intact = fs::read(session.path.join(LOG)).unwrap();
        let before = intact.len() as u64;
        let mut damaged = intact.clone();
        damaged.extend_from_slice(br#"{"type":"message","message":{"role":"assistant""#);
        fs::write(session.path.join(LOG), &damaged).unwrap();
        let admission = start_scripted(
            &session,
            "script",
            2,
            Task::Prompt("own scripted input".into()),
            None,
            None,
            &launch,
        )
        .unwrap();
        assert_eq!(admission.log_end, Some(before));
        assert!(before < damaged.len() as u64);
        let ended = finished(&session, "script");
        let own = ended
            .finished
            .iter()
            .find(|done| done.run == admission.receipt.run)
            .unwrap();
        assert_eq!(own.outcome, Some(Outcome::Completed));
        assert!(own.error.is_none());
        assert!(own.recorded);
        let mut tail = session::follow::Tail::scripted(&session.path, admission.log_end.unwrap());
        let appended = tail.read_through(own.log_end.unwrap()).unwrap().unwrap();
        assert_eq!(tail.bytes(), own.log_end.unwrap());
        assert!(appended.records.iter().any(|(_, record)| {
            matches!(record, Record::Message { message } if message.content.as_deref() == Some("own scripted input"))
        }));
        assert!(!appended.records.iter().any(|(_, record)| {
            matches!(record, Record::Message { message } if message.content.as_deref() == Some("prior run"))
        }));
        assert!(matches!(
            appended.records.last().map(|(_, record)| record),
            Some(Record::Done {
                outcome: Some(Outcome::Completed),
                ..
            })
        ));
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
        let cfg = config_at(tmp.path(), &peer.url);
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", None).unwrap();
        session.attach("script", None).unwrap();
        admit(
            &session,
            "view",
            1,
            Task::Prompt("observed prior run".into()),
            Some(0),
            false,
            None,
            &launch,
        )
        .unwrap();
        let observed = finished(&session, "view").log_end;
        admit(
            &session,
            "view",
            2,
            Task::Prompt("unseen prior run".into()),
            observed,
            false,
            None,
            &launch,
        )
        .unwrap();
        let current = finished(&session, "view").log_end;
        assert!(current.unwrap() > observed.unwrap());
        let before = fs::read(session.path.join(LOG)).unwrap();
        let admission = start_scripted(
            &session,
            "script",
            1,
            Task::Prompt("stale scripted input".into()),
            observed,
            None,
            &launch,
        )
        .unwrap();
        assert_eq!(
            admission.log_end, current,
            "a stale seen is not an output fence"
        );
        let end = Instant::now() + HANG;
        let update = loop {
            let update = poll(&session, "script", admission.receipt.run - 1, 0).unwrap();
            if update.busy.is_none() {
                break update;
            }
            assert!(
                Instant::now() < end,
                "stale scripted preflight did not finish"
            );
            thread::yield_now();
        };
        assert_eq!(update.finished.len(), 1);
        let own = &update.finished[0];
        assert_eq!(own.run, admission.receipt.run);
        assert_eq!(own.error.as_deref(), Some("SessionChanged"));
        assert!(!own.recorded);
        assert!(own.done.is_some());
        assert_eq!(own.log_end, current);
        let mut tail = session::follow::Tail::scripted(&session.path, admission.log_end.unwrap());
        assert!(
            tail.read_through(own.log_end.unwrap())
                .unwrap()
                .unwrap()
                .records
                .is_empty()
        );
        assert_eq!(fs::read(session.path.join(LOG)).unwrap(), before);
        assert!(!session.path.join("damaged-1.jsonl").exists());
        assert_eq!(update.returned[0].receipt, admission.receipt);
        assert_eq!(
            peer.finish().len(),
            2,
            "a stale start must not call the provider"
        );
    }
    #[test]
    fn finished_and_undelivered_scripted_input_are_published_atomically() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("script", None).unwrap();
        let run = next_run().unwrap();
        let mut input = prompt(1, "full\nundelivered scripted prompt");
        input.receipt.client = "script".into();
        input.receipt.run = run;
        let receipt = input.receipt.clone();
        let end = {
            let mut state = lock(&session.state);
            state.busy = Some(run);
            state.initial = Some(input);
            Completion {
                done: None,
                diagnostic: None,
                recorded: false,
                outcome: None,
                error: Some("SyntheticPreflight".into()),
                seen: Some(0),
            }
        };
        let observed = Arc::new(AtomicBool::new(false));
        let checked = observed.clone();
        let reader = Arc::downgrade(&session);
        *lock(&session.after_finish_publish) = Some(Box::new(move || {
            // Deterministically poll just after the publication lock drops,
            // while the worker still holds machine: the old race window.
            let reader = reader.upgrade().unwrap();
            let update = poll(&reader, "script", 0, 0).unwrap();
            assert_eq!(update.finished.len(), 1);
            assert_eq!(update.finished[0].run, run);
            assert_eq!(update.returned.len(), 1);
            assert_eq!(update.returned[0].receipt, receipt);
            assert_eq!(update.returned[0].text, "full\nundelivered scripted prompt");
            reader
                .acknowledge("script", update.returned_cursor)
                .unwrap();
            checked.store(true, Ordering::Release);
        }));
        finish_fixture(&session, end, true);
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
        let mut bytes = serde_json::to_vec(&json!({
            "type":"session", "version":0,
            "environment":["/bin/sh","-c"], "created_ms":0,
        }))
        .unwrap();
        bytes.push(b'\n');
        lh_host::file::create_file(&path.join(LOG), &bytes).unwrap();
        let session = Session::new(path, tmp.path().join("sessions"), Clock::test(None));
        session.attach("script", None).unwrap();
        let admission = start_scripted(
            &session,
            "script",
            1,
            Task::Prompt("refused before inference".into()),
            Some(bytes.len() as u64),
            None,
            &Launch::capture(&cfg).unwrap(),
        )
        .unwrap();
        let update = finished(&session, "script");
        // Exercise the transport serialization as well as the owner capture.
        let status: Status =
            json::parse(&json::encode(&update.status, REPLAY_BYTES).unwrap()).unwrap();
        let update = self::update(&session, "script", 0, status);
        let failed = &update.finished[0];
        assert_eq!(failed.run, admission.receipt.run);
        assert!(!failed.recorded);
        assert_eq!(failed.error.as_deref(), Some("UnsupportedVersion"));
        let diagnostic = failed.diagnostic.as_ref().unwrap();
        assert!(diagnostic.report.contains("\n  found: 0"));
        assert!(
            diagnostic
                .report
                .contains(&format!("\n  expected: {}", session::VERSION))
        );
        assert!(diagnostic.files.is_none());
        assert!(!format!("{failed:?}").contains("found: 0"));
        assert_eq!(failed.log_end, admission.log_end);
        let expected =
            crate::record::Failure::of::<Outcome>(&Err(Error::new("UnsupportedVersion")
                .with(lh_core::error::Fact::Detail("found", "0".into()))
                .with(lh_core::error::Fact::Detail(
                    "expected",
                    session::VERSION.to_string(),
                ))));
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
        assert_eq!(update.returned[0].receipt, admission.receipt);
        assert_eq!(fs::read(session.path.join(LOG)).unwrap(), bytes);
    }
    #[test]
    fn failed_leftovers_return_full_text_per_receipt_and_require_ack_before_reuse() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("reader", None).unwrap();
        let texts = ["first\nsecond\n", "another\nfull prompt"];
        {
            let machine = lock(&session.machine);

            let mut state = lock(&session.state);
            state.busy = Some(1);
            for (index, text) in texts.iter().enumerate() {
                machine.queue.push(text).unwrap();
                state.queued.push_back(prompt(index as u64 + 1, text));
            }
            let end = Completion {
                done: None,
                diagnostic: None,
                recorded: false,
                outcome: None,
                error: Some("Cancelled".into()),
                seen: Some(0),
            };
            drop(state);
            drop(machine);
            finish_fixture(&session, end, true);
        }
        let update = poll(&session, "reader", 0, 0).unwrap();
        assert_eq!(update.busy, None);
        assert_eq!(
            update
                .returned
                .iter()
                .map(|p| p.text.as_str())
                .collect::<Vec<_>>(),
            texts
        );
        assert_ne!(
            update.returned[0].receipt.client,
            update.returned[1].receipt.client
        );
        assert!(session.retained());
        // Losing this response did not remove recovery state.
        assert_eq!(poll(&session, "reader", 0, 0).unwrap().returned.len(), 2);
        // The delivery claim this view took does not expire: polling again
        // with the same returned cursor leaves the text with its holder.
        assert!(
            poll(
                &session,
                "reader",
                update.finished_cursor,
                update.returned_cursor
            )
            .unwrap()
            .returned
            .is_empty()
        );
        assert!(!session.retained());
        assert!(!session.answer(1, 1, Approval::AllowOnce));
        assert!(session.stop(1) != Stop::Stopped);
    }
    #[test]
    fn pending_snapshot_survives_lost_input_and_done_replay_without_recovery_side_effects() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        for client in ["client-1", "client-2", "other"] {
            session.attach(client, None).unwrap();
        }
        fs::create_dir(&session.path).unwrap();
        fs::write(session.path.join(LOG), b"durable record\n").unwrap();
        let parent = Receipt {
            client: "parent".into(),
            id: 7,
            run: 7,
            queued: false,
        };
        let mut first = prompt(1, "PRIVATE-QUEUED-TEXT");
        first.receipt.run = 7;
        let mut second = prompt(2, "PRIVATE-QUEUED-TEXT");
        second.receipt.run = 7;
        let expected = vec![
            parent.clone(),
            first.receipt.clone(),
            second.receipt.clone(),
        ];
        let remaining = second.receipt.clone();
        {
            let machine = lock(&session.machine);

            machine.queue.push(&first.text).unwrap();
            machine.queue.push(&second.text).unwrap();
            let mut state = lock(&session.state);
            state.busy = Some(7);
            state.initial = Some(Prompt {
                receipt: parent,
                text: "PRIVATE-PARENT-PROMPT".into(),
                parent: true,
            });
            state.queued = VecDeque::from([first, second]);
        }
        let initial = poll(&session, "other", 0, 0).unwrap();
        assert_eq!(initial.pending, expected);
        let bytes = json::encode(&initial.status, REPLAY_BYTES).unwrap();
        assert!(
            !String::from_utf8(bytes.clone())
                .unwrap()
                .contains("PRIVATE-")
        );
        assert_eq!(json::parse::<Status>(&bytes).unwrap().queued, expected);
        {
            let mut state = lock(&session.state);
            state
                .event(
                    Event::Record(Record::Message {
                        message: Message::text(Role::User, "PRIVATE-PARENT-PROMPT".into()),
                    }),
                    log_len(&session.path),
                )
                .unwrap();
        }
        // The fixture changes state behind the owner: it says so.
        session.signal.bump();
        assert_eq!(
            poll(&session, "other", 0, 0).unwrap().pending,
            expected[1..]
        );
        {
            let machine = lock(&session.machine);
            let mut state = lock(&session.state);
            state
                .event(
                    Event::Record(Record::Message {
                        message: Message::text(Role::User, "PRIVATE-QUEUED-TEXT".into()),
                    }),
                    log_len(&session.path),
                )
                .unwrap();
            machine.queue.pop();
            // Exact follow-up start state: the remaining accepted receipt
            // becomes initial, retaining its old admission identity/run.
            assert_eq!(machine.queue.take(), ["PRIVATE-QUEUED-TEXT"]);
            state.initial = state.queued.pop_front();

            state.busy = Some(8);
        }
        session.signal.bump();
        let after_consume = poll(&session, "other", 0, 0).unwrap();
        assert_eq!(after_consume.busy, Some(8));
        assert_eq!(
            after_consume.pending.as_slice(),
            std::slice::from_ref(&remaining)
        );
        assert_eq!(
            after_consume.pending[0].run, 7,
            "follow-up does not rewrite receipt identity"
        );
        assert!(
            !String::from_utf8(json::encode(&after_consume.status, REPLAY_BYTES).unwrap())
                .unwrap()
                .contains("PRIVATE-")
        );
        {
            let mut state = lock(&session.state);
            state
                .event(
                    Event::Record(Record::done(&Err(Error::new(Error::CANCELLED)), 0)),
                    log_len(&session.path),
                )
                .unwrap();
            let end = Completion {
                done: None,
                diagnostic: None,
                recorded: true,
                outcome: None,
                error: Some("Cancelled".into()),
                seen: state.log_end,
            };
            drop(state);
            finish_fixture(&session, end, true);
        }
        session.maintain();
        let after_finish = poll(&session, "other", 0, 0).unwrap();
        assert!(after_finish.busy.is_none());
        assert!(after_finish.pending.is_empty());
        assert!(
            after_finish.returned.is_empty(),
            "snapshot does not claim an attached origin's input"
        );
        assert_eq!(lock(&session.state).returned.len(), 1);
        let recovered = poll(&session, "client-2", 0, 0).unwrap();
        assert_eq!(recovered.returned.len(), 1);
        assert_eq!(recovered.returned[0].receipt, remaining);
        assert_eq!(recovered.returned[0].text, "PRIVATE-QUEUED-TEXT");
        poll(&session, "other", 0, 0).unwrap();
        assert_eq!(
            lock(&session.state).returned.len(),
            1,
            "another snapshot cannot acknowledge recovery"
        );
        assert!(
            poll(&session, "client-2", 0, recovered.returned_cursor)
                .unwrap()
                .returned
                .is_empty()
        );
    }

    #[test]
    fn undelivered_parent_snapshot_identity_never_becomes_a_view_return() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", None).unwrap();
        let parent = Receipt {
            client: "parent".into(),
            id: 9,
            run: 9,
            queued: false,
        };
        {
            let mut state = lock(&session.state);
            state.busy = Some(9);
            state.initial = Some(Prompt {
                receipt: parent.clone(),
                text: "parent-only text".into(),
                parent: true,
            });
        }
        assert_eq!(poll(&session, "view", 0, 0).unwrap().pending, [parent]);
        finish_fixture(
            &session,
            Completion {
                done: None,
                diagnostic: None,
                recorded: false,
                outcome: None,
                error: Some("Cancelled".into()),
                seen: None,
            },
            true,
        );
        let ended = poll(&session, "view", 0, 0).unwrap();
        assert!(ended.pending.is_empty());
        assert!(ended.returned.is_empty());
        assert!(lock(&session.state).returned.is_empty());
    }
    #[test]
    fn returns_belong_to_the_attached_origin_and_orphans_remain_recoverable() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        for client in ["client-1", "client-2", "other"] {
            session.attach(client, None).unwrap();
        }
        let second = prompt(2, "second\nfull text").receipt;
        {
            let mut state = lock(&session.state);
            state.give_back(VecDeque::from([
                prompt(1, "first\nfull text"),
                prompt(2, "second\nfull text"),
            ]));
        }
        let other = poll(&session, "other", 0, 0).unwrap();
        assert!(other.returned.is_empty());
        assert_eq!(
            other.returned_cursor, 0,
            "polling another view must not advance its acknowledgment"
        );
        assert_eq!(
            poll(&session, "other", 0, 2).err().unwrap().name(),
            "RuntimeCursor"
        );
        let first = poll(&session, "client-1", 0, 0).unwrap();
        assert_eq!(first.returned.len(), 1);
        assert_eq!(first.returned[0].text, "first\nfull text");
        assert!(
            poll(&session, "client-1", 0, first.returned_cursor)
                .unwrap()
                .returned
                .is_empty()
        );
        // A stalled attached origin keeps its input without monopolizing
        // admission while the combined recovery reservation has room.
        assert!(
            lock(&session.state)
                .reserve(&Task::Prompt("new".into()))
                .is_ok()
        );
        let original = poll(&session, "client-2", 0, 0).unwrap();
        assert_eq!(original.returned[0].receipt, second);
        session.detach("client-2"); // its delivered response was never acknowledged
        let claimed = poll(&session, "other", 0, 0).unwrap();
        assert_eq!(claimed.returned.len(), 1);
        assert_eq!(claimed.returned[0].receipt, second);
        assert_eq!(claimed.returned[0].text, "second\nfull text");
        assert!(
            poll(&session, "client-1", 0, first.returned_cursor)
                .unwrap()
                .returned
                .is_empty()
        );
        session.detach("other"); // losing the recovering view also loses no text
        session.attach("recovery", None).unwrap();
        let recovered = poll(&session, "recovery", 0, 0).unwrap();
        assert_eq!(recovered.returned[0].receipt, second);
        assert_eq!(
            recovered.returned[0].sequence,
            original.returned[0].sequence
        );
        assert_eq!(recovered.returned[0].text, "second\nfull text");
        assert!(session.retained());
        assert!(
            poll(&session, "recovery", 0, recovered.returned_cursor)
                .unwrap()
                .returned
                .is_empty()
        );
        assert!(!session.retained());
    }
    #[test]
    fn acknowledgments_refuse_unoffered_and_wrong_view_cursors_without_losing_text() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        for client in ["client-1", "client-2", "other"] {
            session.attach(client, None).unwrap();
        }
        let mut third = prompt(3, "third\nwhole text");
        third.receipt.client = "client-1".into();
        lock(&session.state).give_back(VecDeque::from([
            prompt(1, "first\nwhole text"),
            prompt(2, "second\nwhole text"),
            third,
        ]));
        let bytes = lock(&session.state).returned_bytes;
        for (client, through) in [("client-1", 1), ("client-2", 2), ("other", 1)] {
            assert_eq!(
                session.acknowledge(client, through).unwrap_err().name(),
                "RuntimeCursor"
            );
            assert_eq!(lock(&session.state).returned_bytes, bytes);
            assert_eq!(lock(&session.state).returned.len(), 3);
        }
        let offered = poll(&session, "client-1", 0, 0).unwrap();
        assert_eq!(offered.returned_cursor, 3);
        // Cursor 2 is below this view's offered high water, but belongs to
        // another origin. Neither it nor a future cursor may erase text.
        for through in [2, 4] {
            assert_eq!(
                session.acknowledge("client-1", through).unwrap_err().name(),
                "RuntimeCursor"
            );
            assert_eq!(lock(&session.state).returned_bytes, bytes);
        }
        session.acknowledge("client-1", 1).unwrap();
        let remaining = lock(&session.state).returned_bytes;
        session.acknowledge("client-1", 1).unwrap();
        assert_eq!(lock(&session.state).returned_bytes, remaining);
        assert_eq!(lock(&session.state).returned.len(), 2);
        session.acknowledge("client-1", 3).unwrap();
        let second = poll(&session, "client-2", 0, 0).unwrap();
        assert_eq!(second.returned.len(), 1);
        assert_eq!(second.returned[0].text, "second\nwhole text");
        session
            .acknowledge("client-2", second.returned_cursor)
            .unwrap();
        assert!(lock(&session.state).returned.is_empty());
        assert_eq!(lock(&session.state).returned_bytes, 0);
    }
    #[test]
    fn nonclaiming_poll_offers_owned_input_but_leaves_orphans_for_other_views() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("browser", None).unwrap();
        session.attach("other", None).unwrap();
        let mut owned = prompt(2, "browser-owned\nwhole text");
        owned.receipt.client = "browser".into();
        lock(&session.state).give_back(VecDeque::from([prompt(1, "orphan\nwhole text"), owned]));
        let idle = poll_claim(&session, "browser", 0, 0, false).unwrap();
        assert_eq!(idle.returned.len(), 1);
        assert_eq!(idle.returned[0].text, "browser-owned\nwhole text");
        assert!(lock(&session.state).returned[0].recipient.is_none());
        session
            .acknowledge("browser", idle.returned_cursor)
            .unwrap();
        let recovered = poll(&session, "other", 0, 0).unwrap();
        assert_eq!(recovered.returned.len(), 1);
        assert_eq!(recovered.returned[0].text, "orphan\nwhole text");
        assert_eq!(lock(&session.state).returned.len(), 1);
    }
    #[test]
    fn late_orphan_offer_cannot_be_covered_by_a_delayed_previous_delivery_ack() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        for client in ["client-1", "client-2"] {
            session.attach(client, None).unwrap();
        }
        lock(&session.state).give_back(VecDeque::from([
            prompt(1, "older orphan\nwhole text"),
            prompt(2, "already offered\nwhole text"),
        ]));
        let first = poll(&session, "client-2", 0, 0).unwrap();
        assert_eq!(first.returned_cursor, 2);
        session.detach("client-1");
        let later = poll(&session, "client-2", 0, 0).unwrap();
        let orphan = later
            .returned
            .iter()
            .find(|input| input.receipt.client == "client-1")
            .unwrap();
        assert!(orphan.sequence > first.returned_cursor);
        assert_eq!(orphan.text, "older orphan\nwhole text");
        session
            .acknowledge("client-2", first.returned_cursor)
            .unwrap();
        // Repeated polling/command piggybacks acknowledge only the earlier
        // actual application, even if a background receive preceded it.
        let pending = poll(&session, "client-2", 0, first.returned_cursor).unwrap();
        assert_eq!(pending.returned.len(), 1);
        assert_eq!(pending.returned[0].sequence, orphan.sequence);
        assert_eq!(pending.returned[0].text, orphan.text);
        session.acknowledge("client-2", orphan.sequence).unwrap();
        assert!(lock(&session.state).returned.is_empty());
    }
    #[test]
    fn recovery_reservations_combine_returned_and_undelivered_count_and_bytes() {
        let mut state = State::default();
        state.give_back(VecDeque::from([prompt(1, &"r".repeat(PROMPT_LIMIT))]));
        state.initial = Some(prompt(2, &"i".repeat(PROMPT_LIMIT - 2)));
        state.queued.push_back(prompt(3, "q"));
        assert!(state.reserve(&Task::Prompt("n".into())).is_ok());
        assert_eq!(
            state
                .reserve(&Task::Prompt("nn".into()))
                .unwrap_err()
                .name(),
            "RuntimeReturnedPending"
        );
        assert_eq!(state.returned.len(), 1);
        assert_eq!(state.returned_bytes, PROMPT_LIMIT);
        assert_eq!(state.queued.len(), 1);
        let mut state = State::default();
        state.give_back((1..=64).map(|id| prompt(id, "r")).collect());
        state.initial = Some(prompt(65, "i"));
        state.queued = (66..=127).map(|id| prompt(id, "q")).collect();
        assert!(state.reserve(&Task::Prompt("n".into())).is_ok());
        state.queued.push_back(prompt(128, "last slot"));
        assert_eq!(
            state.reserve(&Task::Prompt("n".into())).unwrap_err().name(),
            "RuntimeReturnedPending"
        );
        assert!(state.reserve(&Task::Compact(None)).is_ok());
        assert_eq!(state.returned.len(), 64);
        assert_eq!(state.queued.len(), 63);
    }
    #[test]
    fn full_initial_and_full_queue_return_without_weakening_admission_bounds() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("client-1", None).unwrap();
        session.attach("other", None).unwrap();
        {
            let machine = lock(&session.machine);

            let mut state = lock(&session.state);
            state.busy = Some(1);
            state.initial = Some(prompt(1, &"i".repeat(PROMPT_LIMIT)));
            let text = "q".repeat(PROMPT_LIMIT / 64);
            for id in 2..=65 {
                machine.queue.push(&text).unwrap();
                let mut queued = prompt(id, &text);
                queued.receipt.client = "client-1".into();
                state.queued.push_back(queued);
            }
        }
        let pending = poll(&session, "other", 0, 0).unwrap();
        assert_eq!(
            pending.pending.len(),
            65,
            "one initial plus the unchanged 64-entry queue bound"
        );
        assert!(pending.returned.is_empty());
        assert!(
            json::encode(&pending.status, 64 * 1024).is_ok(),
            "maximum prompts do not duplicate their bodies in pending"
        );
        finish_fixture(
            &session,
            Completion {
                done: None,
                diagnostic: None,
                recorded: false,
                outcome: None,
                error: Some("Cancelled".into()),
                seen: Some(0),
            },
            true,
        );
        assert!(poll(&session, "other", 0, 0).unwrap().returned.is_empty());
        assert_eq!(lock(&session.state).returned_bytes, RETURNED_BYTES);
        assert_eq!(
            admit(
                &session,
                "other",
                1,
                Task::Prompt("new".into()),
                None,
                true,
                None,
                &launch
            )
            .unwrap_err()
            .name(),
            "RuntimeReturnedPending"
        );
        let returned = poll(&session, "client-1", 0, 0).unwrap();
        assert_eq!(returned.returned.len(), 65);
        assert_eq!(
            returned
                .returned
                .iter()
                .map(|p| p.text.len())
                .sum::<usize>(),
            RETURNED_BYTES
        );
        assert_eq!(returned.returned[0].text, "i".repeat(PROMPT_LIMIT));
        poll(&session, "client-1", 0, returned.returned_cursor).unwrap();
        assert_eq!(lock(&session.state).returned_bytes, 0);
        assert!(!session.retained());
    }
    #[test]
    fn attachment_name_initializes_only_new_work_and_busy_rename_survives_detach() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([lh_testkit::call(
                0,
                "asked",
                "printf never-executed"
            )])))),
            response(&chat(None)),
            response(&chat(None)),
        ]);
        let cfg = config_at(tmp.path(), &format!("{}/chat/completions", peer.url));
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session
            .attach("origin", Some("initial attachment".into()))
            .unwrap();
        session
            .attach("reader", Some("stale attachment".into()))
            .unwrap();
        let accepted = admit(
            &session,
            "origin",
            1,
            Task::Prompt("initial".into()),
            Some(0),
            true,
            None,
            &launch,
        )
        .unwrap();
        let end = Instant::now() + HANG;
        let question = loop {
            let update = poll(&session, "reader", 0, 0).unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                break question;
            }
            assert!(Instant::now() < end, "approval was not published");
            thread::yield_now();
        };
        let history = session::history(&session.path, &lh_host::cancel::Flag::new(false)).unwrap();
        let base = history.settings.unwrap();
        assert_eq!(base.name.as_deref(), Some("initial attachment"));
        let now = Settings {
            name: Some("renamed while busy".into()),
            environment: None,
            ..base.clone()
        };
        let before = fs::metadata(session.path.join(LOG)).unwrap().len();
        session
            .settle(Some(accepted.run), Some(&base), &now, None)
            .unwrap();
        assert_eq!(fs::metadata(session.path.join(LOG)).unwrap().len(), before);
        assert!(!lock(&session.state).handle.as_ref().unwrap().stopped());
        session.detach("origin");
        assert!(session.answer(accepted.run, question.id, Approval::Deny));
        let update = finished(&session, "reader");
        assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
        let history = session::history(&session.path, &lh_host::cancel::Flag::new(false)).unwrap();
        assert_eq!(history.settings, Some(now.clone()));
        assert!(!lock(&session.state).settings_pending);
        let end = fs::metadata(session.path.join(LOG)).unwrap().len();
        assert_eq!(
            update.log_end,
            Some(end),
            "the published cutoff is the log's own end"
        );
        assert!(
            lh_testkit::records(&session.path.join(LOG))
                .iter()
                .any(|record| record["type"] == "settings")
        );
        admit(
            &session,
            "reader",
            2,
            Task::Prompt("next".into()),
            update.log_end,
            true,
            None,
            &launch,
        )
        .unwrap();
        finished(&session, "reader");
        assert_eq!(
            session::history(&session.path, &lh_host::cancel::Flag::new(false))
                .unwrap()
                .settings
                .unwrap()
                .name,
            now.name
        );
        assert_eq!(peer.finish().len(), 3);
    }
    #[test]
    fn authority_maintenance_applies_deferred_settings_once_per_pass_round_robin() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let registry = Registry::new(None, Clock::test(None), true).unwrap();
        let base = Settings {
            name: Some("before".into()),
            profile: cfg.name.clone(),
            effort: None,
            environment: None,
        };
        let now = Settings {
            name: Some("after".into()),
            environment: None,
            ..base.clone()
        };
        let mut owners = Vec::new();
        let mut before = Vec::new();
        for index in 0..32 {
            let owner = registry
                .session(&tmp.path().join(format!("s-{index:02}")))
                .unwrap();
            {
                let (mut writer, _) = session::Session::open(&owner.path).unwrap();
                writer
                    .start(
                        lh_core::record::Header {
                            environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
                            created_ms: 0,
                        },
                        lh_host::config::frame(&cfg, &[]),
                    )
                    .unwrap();
                writer.append(Record::Settings(base.clone())).unwrap();
            }
            before.push(fs::read(owner.path.join(LOG)).unwrap());
            lock(&owner.state).busy = Some(index + 1);
            owner
                .settle(Some(index + 1), Some(&base), &now, None)
                .unwrap();
            // Finish every worker before maintenance: publication must not
            // bypass the settings budget or apply twice for its selected owner.
            finish_fixture(
                &owner,
                Completion {
                    done: None,
                    diagnostic: None,
                    recorded: false,
                    outcome: None,
                    error: Some("Cancelled".into()),
                    seen: None,
                },
                true,
            );
            owners.push(owner);
        }
        for (pass, selected) in owners.iter().enumerate() {
            registry.maintain();
            for (index, owner) in owners.iter().enumerate() {
                assert_eq!(owner.busy(), None, "completion {index} was not reconciled");
                assert_eq!(lock(&owner.state).settings_pending, index > pass);
                assert_eq!(
                    fs::read(owner.path.join(LOG)).unwrap() != before[index],
                    index <= pass,
                    "pass {pass}, owner {index}"
                );
            }
            let history =
                session::history(&selected.path, &lh_host::cancel::Flag::new(false)).unwrap();
            assert_eq!(history.settings.as_ref(), Some(&now));
        }
        assert!(!registry.active());
    }
    #[test]
    fn idle_admission_does_not_write_deferred_settings_over_its_seen_boundary() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let cfg = config_at(tmp.path(), &peer.url);
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", Some("before".into())).unwrap();
        let weak = Arc::downgrade(&session);
        *lock(&session.before_finish) = Some(Box::new(move || {
            let session = weak.upgrade().unwrap();
            let base = session::history(&session.path, &lh_host::cancel::Flag::new(false))
                .unwrap()
                .settings
                .unwrap();
            session
                .settle(
                    session.busy(),
                    Some(&base),
                    &Settings {
                        name: Some("after".into()),
                        environment: None,
                        ..base.clone()
                    },
                    None,
                )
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
        let first = admit(
            &session,
            "view",
            1,
            Task::Prompt("first".into()),
            Some(0),
            true,
            None,
            &launch,
        )
        .unwrap();
        let idle = observed.recv_timeout(HANG).unwrap();
        assert_eq!(idle.finished[0].run, first.run);
        assert_eq!(idle.finished[0].outcome, Some(Outcome::Completed));
        let second = admit(
            &session,
            "view",
            2,
            Task::Prompt("second".into()),
            idle.log_end,
            true,
            None,
            &launch,
        )
        .unwrap();
        let ended = finished(&session, "view");
        assert_eq!(ended.finished.len(), 1, "status keeps the last run end");
        assert_eq!(ended.finished[0].run, second.run);
        assert!(
            ended
                .finished
                .iter()
                .all(|end| end.recorded && end.outcome == Some(Outcome::Completed))
        );
        assert!(ended.returned.is_empty());
        assert!(!lock(&session.state).settings_pending);
        assert_eq!(
            session::history(&session.path, &lh_host::cancel::Flag::new(false))
                .unwrap()
                .settings
                .unwrap()
                .name
                .as_deref(),
            Some("after")
        );
        assert_eq!(peer.finish().len(), 2);
    }
    #[test]
    fn a_settings_change_that_fails_to_save_is_dropped_and_lets_the_runtime_exit() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let cfg = config_at(tmp.path(), &peer.url);
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", Some("before".into())).unwrap();
        admit(
            &session,
            "view",
            1,
            Task::Prompt("first".into()),
            Some(0),
            true,
            None,
            &launch,
        )
        .unwrap();
        finished(&session, "view");
        let base = session::history(&session.path, &lh_host::cancel::Flag::new(false))
            .unwrap()
            .settings
            .unwrap();
        let rename = |name: &str| Settings {
            name: Some(name.into()),
            environment: None,
            ..base.clone()
        };
        // Saved now, while idle: the caller is told, and nothing waits.
        let writer = session::Session::existing(&session.path).unwrap();
        let error = session
            .settle(None, Some(&base), &rename("idle rename"), None)
            .unwrap_err();
        assert_eq!(error.name(), "SessionBusy");
        assert!(!lock(&session.state).settings_pending);
        assert!(!session.retained(), "a failed save holds the runtime");
        drop(writer);
        // Deferred behind a run, then refused as the run ends: dropped too.
        let weak = Arc::downgrade(&session);
        let renamed = rename("deferred rename");
        let held = Arc::new(Mutex::new(None));
        let holder = Arc::clone(&held);
        *lock(&session.before_finish) = Some(Box::new(move || {
            let session = weak.upgrade().unwrap();
            session
                .settle(session.busy(), Some(&base), &renamed, None)
                .unwrap();
            assert!(lock(&session.state).settings_pending);
            // Held until the maintenance that would save it has run.
            *lock(&holder) = Some(session::Session::existing(&session.path).unwrap());
        }));
        admit(
            &session,
            "view",
            2,
            Task::Prompt("second".into()),
            None,
            true,
            None,
            &launch,
        )
        .unwrap();
        let ended = finished(&session, "view");
        assert!(
            ended
                .finished
                .iter()
                .all(|end| end.outcome == Some(Outcome::Completed))
        );
        session.maintain();
        drop(lock(&held).take());
        assert!(!lock(&session.state).settings_pending);
        assert!(
            !session.retained(),
            "a failed deferred save holds the runtime"
        );
        let saved = session::history(&session.path, &lh_host::cancel::Flag::new(false)).unwrap();
        let name = saved.settings.unwrap().name;
        assert!(!matches!(
            name.as_deref(),
            Some("idle rename" | "deferred rename")
        ));
        let warnings = session.status("view", 0, 0, true).unwrap().warnings;
        let refused = |content: &str| content == "settings not saved: SessionBusy";
        assert_eq!(warnings.iter().filter(|(_, c)| refused(c)).count(), 2);
        assert_eq!(peer.finish().len(), 2);
    }
    #[test]
    fn a_follow_up_that_cannot_start_says_why_and_returns_its_prompt() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let cfg = config_at(tmp.path(), &peer.url);
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", None).unwrap();
        let weak = Arc::downgrade(&session);
        let queued = launch.clone();
        *lock(&session.before_finish) = Some(Box::new(move || {
            let session = weak.upgrade().unwrap();
            let run = session.busy();
            let receipt =
                submit_target(&session, "view", 2, "queued".into(), None, run, &queued).unwrap();
            assert!(receipt.queued);
            // The follow-up gets no run id.
            session.run_limit.store(true, Ordering::Relaxed);
        }));
        admit(
            &session,
            "view",
            1,
            Task::Prompt("first".into()),
            Some(0),
            true,
            None,
            &launch,
        )
        .unwrap();
        let ended = finished(&session, "view");
        assert_eq!(ended.finished.len(), 1, "no follow-up ran");
        assert_eq!(ended.returned.len(), 1);
        assert_eq!(ended.returned[0].text, "queued");
        let warnings = session.status("view", 0, 0, true).unwrap().warnings;
        assert!(
            warnings
                .iter()
                .any(|(_, content)| content.starts_with("follow-up not started: ")),
            "{warnings:?}"
        );
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn pending_settings_merge_only_changed_fields_and_effort_preserves_the_frame() {
        let tmp = tempdir();
        let cfg = config_at(tmp.path(), "http://127.0.0.1:1/chat/completions");
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("reader", None).unwrap();
        let base = Settings {
            name: Some("old".into()),
            profile: cfg.name.clone(),
            effort: None,
            environment: None,
        };
        let mut frame = lh_host::config::frame(&cfg, &[]);
        frame.instructions = "newest independently edited instructions\n".into();
        frame.max_tokens = Some(1234);
        {
            let (mut writer, _) = session::Session::open(&session.path).unwrap();
            writer
                .start(
                    lh_core::record::Header {
                        environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
                        created_ms: 0,
                    },
                    frame.clone(),
                )
                .unwrap();
            writer.append(Record::Settings(base.clone())).unwrap();
        }
        lock(&session.state).busy = Some(7); // deterministic deferred-settings boundary
        let renamed = Settings {
            name: None,
            environment: None,
            ..base.clone()
        };
        session
            .settle(Some(7), Some(&base), &renamed, None)
            .unwrap();
        let other = Settings {
            profile: "other".into(),
            effort: Some(Effort::High),
            environment: None,
            ..base.clone()
        };
        session
            .settle(Some(7), Some(&base), &other, Some(Effort::High))
            .unwrap();
        assert!(session.retained());
        assert_eq!(
            session
                .settle(Some(8), Some(&base), &base, None)
                .unwrap_err()
                .name(),
            "RuntimeChanged"
        );
        finish_fixture(
            &session,
            Completion {
                done: None,
                diagnostic: None,
                recorded: false,
                outcome: None,
                error: Some("Cancelled".into()),
                seen: None,
            },
            true,
        );
        session.maintain();
        let history = session::history(&session.path, &lh_host::cancel::Flag::new(false)).unwrap();
        assert_eq!(
            history.settings,
            Some(Settings {
                name: None,
                profile: "other".into(),
                environment: None,
                effort: Some(Effort::High)
            })
        );
        frame.effort = Some(Effort::High);
        assert_eq!(history.frame, Some(frame));
        let records = lh_testkit::records(&session.path.join(LOG));
        let edits: Vec<_> = records.iter().rev().take(2).rev().collect();
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0]["type"], json!("settings"));
        assert_eq!(edits[1]["type"], json!("frame"));
        let end = fs::metadata(session.path.join(LOG)).unwrap().len();
        assert_eq!(poll(&session, "reader", 0, 0).unwrap().log_end, Some(end));
        assert!(!session.retained());
    }
    #[test]
    fn pre_first_turn_name_overrides_attachment_without_creating_an_empty_log() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let cfg = config_at(tmp.path(), &format!("{}/chat/completions", peer.url));
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session
            .attach("origin", Some("stale attachment".into()))
            .unwrap();
        let now = Settings {
            name: None,
            profile: cfg.name.clone(),
            effort: None,
            environment: None,
        };
        session.settle(None, None, &now, None).unwrap();
        assert!(!session.path.exists());
        assert!(!session.retained());
        admit(
            &session,
            "origin",
            1,
            Task::Prompt("initial".into()),
            Some(0),
            true,
            None,
            &Launch::capture(&cfg).unwrap(),
        )
        .unwrap();
        finished(&session, "origin");
        assert_eq!(
            session::history(&session.path, &lh_host::cancel::Flag::new(false))
                .unwrap()
                .settings
                .unwrap()
                .name,
            None
        );
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn runtime_interrupt_returns_leftovers_and_never_starts_a_completed_followup() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("client-1", None).unwrap();
        let old_servers = Arc::downgrade(lock(&session.machine).servers.as_ref().unwrap());
        {
            let machine = lock(&session.machine);
            machine.queue.push("late\ncomplete prompt").unwrap();
            let mut state = lock(&session.state);
            state.busy = Some(7);
            state.queued.push_back(prompt(1, "late\ncomplete prompt"));
            let end = Completion {
                done: None,
                diagnostic: None,
                recorded: true,
                outcome: Some(Outcome::Completed),
                error: None,
                seen: Some(0),
            };
            drop(state);
            drop(machine);
            session.interrupt();
            finish_fixture(&session, end, true);
        }
        // Interrupt returns the queued input instead of starting a follow-up.
        session.shutdown();
        session.reaper.drain();
        assert!(
            old_servers.upgrade().is_none(),
            "MCP ownership must end even while this view holds the Session"
        );
        let update = poll(&session, "client-1", 0, 0).unwrap();
        assert_eq!(update.busy, None);
        assert_eq!(update.finished.len(), 1);
        assert_eq!(
            update.finished[0].error.as_deref(),
            Some("RuntimeInterrupted")
        );
        assert_eq!(update.finished[0].outcome, None);
        assert_eq!(update.returned[0].text, "late\ncomplete prompt");
        assert_eq!(
            session.attach("late", None).unwrap_err().name(),
            "RuntimeStopping"
        );
    }
    #[test]
    fn prompt_record_callbacks_only_remove_the_matching_admission_once() {
        let tmp = tempdir();
        fs::write(tmp.path().join(LOG), b"record\n").unwrap();
        let mut state = State {
            initial: Some(prompt(1, "same")),
            queued: VecDeque::from([prompt(2, "same"), prompt(3, "later")]),
            ..State::default()
        };
        let mut compact = Message::text(Role::User, "same".into());
        compact.prompt = Some(lh_core::conversation::Prompt::Compact);
        state
            .event(
                Event::Record(Record::Message { message: compact }),
                log_len(tmp.path()),
            )
            .unwrap();
        assert!(
            state.initial.is_some(),
            "compaction's same-text prompt was not the admitted input"
        );
        for remaining in [2, 1] {
            state
                .event(
                    Event::Record(Record::Message {
                        message: Message::text(Role::User, "same".into()),
                    }),
                    log_len(tmp.path()),
                )
                .unwrap();
            assert_eq!(state.queued.len(), remaining);
        }
        assert_eq!(state.queued.front().unwrap().receipt.id, 3);
    }
    #[test]
    fn parent_prompt_count_cutoff_is_exact_and_never_moves_to_queued_input() {
        let tmp = tempdir();
        let work = Work::new();
        let mut initial = prompt(1, "same text");
        initial.parent = true;
        let mut state = State {
            initial: Some(initial),
            work: Some(work.clone()),
            queued: VecDeque::from([prompt(2, "same text")]),
            ..State::default()
        };
        let mut compact = Message::text(Role::User, "same text".into());
        compact.prompt = Some(lh_core::conversation::Prompt::Resume);
        fs::write(tmp.path().join(LOG), b"resume record\n").unwrap();
        state
            .event(
                Event::Record(Record::Message { message: compact }),
                log_len(tmp.path()),
            )
            .unwrap();
        assert_eq!(work.parent_end(), None);
        fs::write(
            tmp.path().join(LOG),
            b"resume record\nparent prompt record\n",
        )
        .unwrap();
        state
            .event(
                Event::Record(Record::Message {
                    message: Message::text(Role::User, "same text".into()),
                }),
                log_len(tmp.path()),
            )
            .unwrap();
        let cutoff = fs::metadata(tmp.path().join(LOG)).unwrap().len();
        assert_eq!(work.parent_end(), Some(cutoff));
        assert_eq!(state.queued.len(), 1);
        fs::write(
            tmp.path().join(LOG),
            b"resume record\nparent prompt record\nqueued input record\n",
        )
        .unwrap();
        state
            .event(
                Event::Record(Record::Message {
                    message: Message::text(Role::User, "same text".into()),
                }),
                log_len(tmp.path()),
            )
            .unwrap();
        assert!(state.queued.is_empty());
        assert_eq!(work.parent_end(), Some(cutoff));
    }
    #[test]
    fn worker_unwind_reports_one_failure_and_notifies_its_linked_parent_once() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(Some(json!([lh_testkit::call(
            0,
            "unwind",
            "printf never-executed"
        )]))))]);
        let cfg = config_at(tmp.path(), &peer.url);
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", None).unwrap();
        let work = Work::new();
        let link = Link {
            parent: None,
            label: "child".into(),
            flag: Arc::new(lh_host::cancel::Flag::new(false)),
        };
        let (notify, notified) = std::sync::mpsc::channel();
        lock(&session.machine).pin = Some(Pin {
            work: work.clone(),
            link: link.clone(),
            on_end: Arc::new(move || notify.send(()).unwrap()),
        });
        {
            let mut state = lock(&session.state);
            state.busy = Some(9);
            state.work = Some(work.clone());
            state.link = Some(link);
            state.pinned = true;
        }
        let mut run = session.target(9, Some(0));
        run.output = Arc::new(|_| panic!("engine output unwind"));
        run.handle = control::Handle::new(&run.output);
        session.clone().work(
            cfg,
            Task::Prompt("not inferred".into()),
            None,
            run,
            true,
            None,
            NativeHost::default(),
        );
        let failed = poll(&session, "view", 0, 0).unwrap();
        assert_eq!(failed.finished.len(), 1);
        assert_eq!(
            failed.finished[0].error.as_deref(),
            Some("RuntimeEngineFailed")
        );
        assert!(!failed.finished[0].recorded);
        assert_eq!(peer.finish().len(), 1);
        let error = work.outcome().unwrap().unwrap_err();
        assert_eq!(error.name(), "ChildFailed");
        assert!(error.facts().iter().any(|fact| matches!(fact,
            lh_core::error::Fact::Reason(reason) if reason == "RuntimeEngineFailed")));
        assert_eq!(notified.try_recv(), Ok(()));
        assert_eq!(
            notified.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
    }
    #[test]
    fn late_followup_uses_the_same_worker_original_launch_and_fresh_control_target() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None)), response(&chat(None))]);
        let mut cfg = config_at(tmp.path(), &peer.url);
        cfg.variables = Arc::new(Variables::new(vec![(
            "LH_SAVED_WORKER".into(),
            "original".into(),
        )]));
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", Some("before".into())).unwrap();
        let servers = lock(&session.machine).servers.as_ref().unwrap().clone();
        let expected_variables = launch.load().unwrap().variables;
        assert!(expected_variables.directory().is_some());
        let path = cfg.path.clone();
        let mut queued_launch = launch.clone();
        queued_launch.model = "unrelated-submitter-model".into();
        // A follow-up queued from elsewhere runs where its turn runs.
        queued_launch.directory = b"/elsewhere".to_vec();
        queued_launch.variables = vec![(
            b"LH_SAVED_WORKER".to_vec(),
            b"not-the-accepted-environment".to_vec(),
        )];
        let (threads, observed) = std::sync::mpsc::channel();
        let weak = Arc::downgrade(&session);
        *lock(&session.before_finish) = Some(Box::new(move || {
            let session = weak.upgrade().unwrap();
            threads.send(thread::current().id()).unwrap();
            let variables = lock(&session.machine).variables.as_ref().unwrap().clone();
            assert!(*variables == *expected_variables);
            // This is after turn::run returned: neither a writer nor machine
            // lock may be retained while accepted work waits to continue.
            drop(session::Session::existing(&session.path).unwrap());
            let (old, stale) = {
                let state = lock(&session.state);
                (state.busy.unwrap(), state.handle.as_ref().unwrap().clone())
            };
            let queued = submit_target(
                &session,
                "view",
                2,
                "late complete input".into(),
                None,
                Some(old),
                &queued_launch,
            )
            .unwrap();
            assert_eq!(queued.run, old);
            assert!(queued.queued);
            let base = session::history(&session.path, &lh_host::cancel::Flag::new(false))
                .unwrap()
                .settings
                .unwrap();
            session
                .settle(
                    Some(old),
                    Some(&base),
                    &Settings {
                        name: Some("after".into()),
                        environment: None,
                        ..base.clone()
                    },
                    None,
                )
                .unwrap();
            // Reopening the config would fail: the accepted follow-up must
            // keep its resolved launch, not the next submitter’s settings.
            fs::write(path, b"not valid configuration").unwrap();
            let weak = Arc::downgrade(&session);
            *lock(&session.before_finish) = Some(Box::new(move || {
                let session = weak.upgrade().unwrap();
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
            }));
        }));
        let receipt = admit(
            &session,
            "view",
            1,
            Task::Prompt("first input".into()),
            Some(0),
            true,
            None,
            &launch,
        )
        .unwrap();
        let ended = finished(&session, "view");
        let first = observed.recv_timeout(HANG).unwrap();
        assert_eq!(
            observed.recv_timeout(HANG).unwrap(),
            first,
            "accepted follow-ups must not start another worker"
        );
        assert_eq!(ended.finished.len(), 1, "status keeps the last run end");
        assert!(ended.finished[0].run > receipt.run);
        assert!(
            ended
                .finished
                .iter()
                .all(|end| end.outcome == Some(Outcome::Completed) && end.recorded)
        );
        assert!(ended.pending.is_empty());
        assert!(ended.returned.is_empty());
        assert!(!lock(&session.state).settings_pending);
        drop(session::Session::existing(&session.path).unwrap());
        let history = session::history(&session.path, &lh_host::cancel::Flag::new(false)).unwrap();
        assert_eq!(history.settings.unwrap().name.as_deref(), Some("after"));
        let requests = peer.finish();
        assert_eq!(requests.len(), 2);
        let followup: serde_json::Value = serde_json::from_slice(&requests[1].body).unwrap();
        assert_eq!(followup["model"], "synthetic");
        assert!(
            followup["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|message| message["role"] == "user"
                    && message["content"] == "late complete input")
        );
    }
    #[test]
    fn a_done_the_log_cannot_keep_starts_no_followup_and_shows_its_token() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let cfg = config_at(tmp.path(), &peer.url);
        let launch = Launch::capture(&cfg).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("view", None).unwrap();
        lh_host::session::fault::plant(&session.path, "done");
        let weak = Arc::downgrade(&session);
        let queued_launch = launch.clone();
        *lock(&session.before_finish) = Some(Box::new(move || {
            let session = weak.upgrade().unwrap();
            let run = lock(&session.state).busy.unwrap();
            let queued = submit_target(
                &session,
                "view",
                2,
                "queued input".into(),
                None,
                Some(run),
                &queued_launch,
            )
            .unwrap();
            assert!(queued.queued);
        }));
        let receipt = admit(
            &session,
            "view",
            1,
            Task::Prompt("first input".into()),
            Some(0),
            true,
            None,
            &launch,
        )
        .unwrap();
        let ended = finished(&session, "view");
        assert_eq!(ended.finished.len(), 1, "no follow-up builds on it");
        assert_eq!(ended.finished[0].run, receipt.run);
        assert_eq!(ended.finished[0].outcome, Some(Outcome::Completed));
        assert!(!ended.finished[0].recorded);
        let returned: Vec<_> = ended.returned.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(returned, ["queued input"]);
        let status = session.status("view", 0, 0, false).unwrap();
        assert!(status.log_failed);
        assert!(
            status
                .warnings
                .iter()
                .any(|(_, w)| w.starts_with(turn::LOG_FAILED)),
            "{:?}",
            status.warnings
        );
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn prompt_admitted_after_last_deliver_starts_a_subsequent_normal_turn() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let config_path = tmp.path().join("config.json");
        lh_testkit::write(
            &config_path,
            lh_testkit::config(
                json!({"endpoint":format!("{}/chat/completions",peer.url),"model":"synthetic"}),
            ),
        );
        let mut cfg = Config::load(&config_path, None).unwrap();
        cfg.variables = Arc::new(Variables::new(Vec::new()));
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("reader", None).unwrap();
        let initial_run = next_run().unwrap();
        // Precisely the state at the last-deliver/Finished boundary, without
        // timing sleeps or a second engine: the follow-up uses the real session worker.
        {
            let mut machine = lock(&session.machine);

            machine.cfg = Some(cfg);
            machine.queue.push("late\ncomplete prompt").unwrap();
            let mut state = lock(&session.state);
            state.busy = Some(initial_run);
            state.queued.push_back(prompt(7, "late\ncomplete prompt"));
            let end = Completion {
                done: None,
                diagnostic: None,
                recorded: true,
                outcome: Some(Outcome::Completed),
                error: None,
                seen: Some(0),
            };
            drop(state);
            drop(machine);
            finish_fixture(&session, end, true);
        }
        session.maintain();
        let end = Instant::now() + HANG;
        loop {
            let update = poll(&session, "reader", 0, 0).unwrap();
            if update.busy.is_none() {
                assert!(update.returned.is_empty());
                // Status keeps the last run end: the follow-up's.
                assert_eq!(update.finished.len(), 1);
                assert!(update.finished[0].run > initial_run);
                assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
                break;
            }
            assert!(Instant::now() < end, "follow-up turn did not finish");
            thread::yield_now();
        }
        let requests = peer.finish();
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert!(
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "user" && m["content"] == "late\ncomplete prompt")
        );
    }
    #[test]
    fn scripted_completion_stays_fenced_while_noninteractive_view_followup_is_running() {
        use std::io::Write;
        let tmp = tempdir();
        let (arrived, arrival) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let peer = Peer::serve(1, move |_, stream| {
            arrived.send(()).unwrap();
            released.recv_timeout(HANG).unwrap();
            let _ = stream.write_all(&response(&chat(Some(json!([lh_testkit::call(
                0,
                "followup-scripted",
                "printf never-executed"
            )])))));
        });
        let cfg = config_at(tmp.path(), &peer.url);
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("script", None).unwrap();
        session.attach("view", None).unwrap();
        let own_done = Record::done(&Ok(Outcome::Completed), 0);
        let before = {
            let (mut writer, _) = session::Session::open(&session.path).unwrap();
            writer
                .start(
                    lh_core::record::Header {
                        environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
                        created_ms: 0,
                    },
                    lh_host::config::frame(&cfg, &[]),
                )
                .unwrap();
            writer.append(Record::Started { at_ms: 0 }).unwrap();
            writer
                .append(Record::Message {
                    message: Message::text(Role::User, "own input".into()),
                })
                .unwrap();
            writer.append(own_done.clone()).unwrap();
            writer.bytes()
        };
        let own_run = next_run().unwrap();
        // Model the exact post-last-delivery boundary. The follow-up engine
        // is real and held at its request, not a sleep or guessed schedule.
        {
            let mut machine = lock(&session.machine);

            machine.cfg = Some(cfg);
            machine.queue.push("late view input").unwrap();
            let mut state = lock(&session.state);
            state.busy = Some(own_run);
            state.log_end = Some(before);
            let mut late = prompt(7, "late view input");
            late.receipt.client = "view".into();
            late.receipt.run = own_run;
            state.queued.push_back(late);
            state
                .event(Event::Record(own_done), log_len(&session.path))
                .unwrap();
            let end = Completion {
                recorded: true,
                done: None,
                diagnostic: None,
                outcome: Some(Outcome::Completed),
                error: None,
                seen: Some(before),
            };
            drop(state);
            drop(machine);
            finish_fixture(&session, end, false);
        }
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
        let mut tail = session::follow::Tail::scripted(&session.path, 0);
        let own = tail.read_through(before).unwrap().unwrap();
        assert_eq!(tail.bytes(), before);
        assert!(
            own.records
                .iter()
                .any(|(_, record)| matches!(record, Record::Done { .. }))
        );
        assert!(!own.records.iter().any(|(_, record)| {
            matches!(record, Record::Message { message } if message.content.as_deref() == Some("late view input"))
        }));
        release.send(()).unwrap();
        let end = Instant::now() + HANG;
        loop {
            let ended = poll(&session, "script", 0, 0).unwrap();
            assert!(
                ended.questions.is_empty(),
                "queued view input must not enable approvals"
            );
            if ended.busy.is_none() {
                // Status keeps the last run end: the follow-up's.
                assert_eq!(ended.finished.len(), 1);
                assert_eq!(ended.finished[0].run, followup);
                assert_eq!(ended.finished[0].outcome, Some(Outcome::ApprovalRequired));
                break;
            }
            assert!(
                Instant::now() < end,
                "noninteractive follow-up did not finish"
            );
            thread::yield_now();
        }
        assert_eq!(peer.finish().len(), 1);
    }
    #[test]
    fn accepted_followup_keeps_running_settings_then_saves_deferred_edits() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(None))]);
        let mut cfg = config_at(tmp.path(), &format!("{}/chat/completions", peer.url));
        // An effective override updates both saved settings and the profile
        // from which the accepted request frame is built.
        cfg.set_effort(Effort::Low).unwrap();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("reader", None).unwrap();
        let base = Settings {
            name: Some("old".into()),
            profile: cfg.name.clone(),
            effort: cfg.effort,
            environment: None,
        };
        let before = {
            let (mut writer, _) = session::Session::open(&session.path).unwrap();
            writer
                .start(
                    lh_core::record::Header {
                        environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
                        created_ms: 0,
                    },
                    lh_host::config::frame(&cfg, &[]),
                )
                .unwrap();
            writer.append(Record::Settings(base.clone())).unwrap();
            writer.bytes()
        };
        let run = next_run().unwrap();
        {
            let mut machine = lock(&session.machine);
            machine.cfg = Some(cfg);
            machine.queue.push("late\ncomplete prompt").unwrap();
            let mut state = lock(&session.state);
            state.busy = Some(run);
            state.log_end = Some(before);
            state.queued.push_back(prompt(1, "late\ncomplete prompt"));
        }
        let now = Settings {
            name: Some("new".into()),
            profile: "other".into(),
            effort: Some(Effort::High),
            environment: None,
        };
        session
            .settle(Some(run), Some(&base), &now, Some(Effort::High))
            .unwrap();
        finish_fixture(
            &session,
            Completion {
                done: None,
                diagnostic: None,
                recorded: true,
                outcome: Some(Outcome::Completed),
                error: None,
                seen: Some(before),
            },
            true,
        );
        session.maintain();
        let update = finished(&session, "reader");
        assert_eq!(update.finished.len(), 1);
        assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
        assert!(
            update.finished[0].error.is_none(),
            "deferred settings must not invalidate already accepted work"
        );
        assert!(update.returned.is_empty());
        let history = session::history(&session.path, &lh_host::cancel::Flag::new(false)).unwrap();
        assert_eq!(history.settings, Some(now));
        assert_eq!(history.frame.unwrap().effort, Some(Effort::High));
        let requests = peer.finish();
        assert_eq!(requests.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(
            body["reasoning_effort"], "low",
            "accepted work must keep its original effort"
        );
    }
    #[test]
    fn a_view_that_never_polled_learns_the_pending_approval_from_status() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([lh_testkit::call(
                0,
                "asked",
                "printf never-executed"
            )])))),
            response(&chat(None)),
        ]);
        let cfg = config_at(tmp.path(), &peer.url);
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("origin", None).unwrap();
        let launch = Launch::capture(&cfg).unwrap();
        let accepted = admit(
            &session,
            "origin",
            1,
            Task::Prompt("ask before executing".into()),
            Some(0),
            true,
            None,
            &launch,
        )
        .unwrap();
        let end = Instant::now() + HANG;
        let asked = loop {
            let update = poll(&session, "origin", 0, 0).unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                break question;
            }
            assert!(Instant::now() < end, "approval was not published");
            thread::yield_now();
        };
        session.detach("origin");
        session.attach("late", None).unwrap();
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
        assert_eq!(status.seen, poll(&session, "late", 0, 0).unwrap().log_end);
    }

    #[test]
    fn a_warning_lives_in_memory_and_a_view_that_joins_after_it_still_reads_it() {
        let tmp = tempdir();
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("origin", None).unwrap();
        // No file may hold a warning: it can echo the provider's words.
        lock(&session.state)
            .warn("provider: synthetic".into())
            .unwrap();
        session.attach("late", None).unwrap();
        let status = session.status("late", 0, 0, true).unwrap();
        assert_eq!(status.warnings.len(), 1);
        assert_eq!(status.warnings[0].1, "provider: synthetic");
        let seen = status.warnings[0].0;
        let again = session.status("late", 0, seen, true).unwrap();
        assert!(again.warnings.is_empty(), "a warning is read once");
    }

    #[test]
    fn unanswered_approval_survives_losing_every_view_and_can_be_answered_after_reattach() {
        let tmp = tempdir();
        let peer = Peer::start(vec![
            response(&chat(Some(json!([lh_testkit::call(
                0,
                "asked",
                "printf never-executed"
            )])))),
            response(&chat(None)),
        ]);
        let cfg = config_at(tmp.path(), &peer.url);
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        session.attach("origin", None).unwrap();
        let accepted = admit(
            &session,
            "origin",
            1,
            Task::Prompt("ask before executing".into()),
            Some(0),
            true,
            None,
            &Launch::capture(&cfg).unwrap(),
        )
        .unwrap();
        let end = Instant::now() + HANG;
        let asked = loop {
            let update = poll(&session, "origin", 0, 0).unwrap();
            if let Some(question) = update.questions.into_iter().next() {
                break question;
            }
            assert!(Instant::now() < end, "approval was not published");
            thread::yield_now();
        };
        session.detach("origin");
        session.maintain();
        assert!(!session.attached());
        assert_eq!(session.busy(), Some(accepted.run));
        assert!(session.accepting(accepted.run));
        assert_eq!(session.questions()[0].id, asked.id);
        session.attach("returning", None).unwrap();
        let update = poll(&session, "returning", 0, 0).unwrap();
        assert_eq!(update.questions.len(), 1);
        assert_eq!(update.questions[0].id, asked.id);
        assert!(session.answer(asked.run, asked.id, Approval::Deny));
        let update = finished(&session, "returning");
        assert!(update.questions.is_empty());
        assert_eq!(lock(&session.state).question_bytes, 0);
        assert_eq!(update.finished[0].outcome, Some(Outcome::Completed));
        assert_eq!(peer.finish().len(), 2);
    }

    #[test]
    fn question_budget_failure_finishes_the_owner_without_permission() {
        let tmp = tempdir();
        let peer = Peer::start(vec![response(&chat(Some(json!([lh_testkit::call(
            0,
            "asked",
            "printf never-executed"
        )]))))]);
        let cfg = config_at(tmp.path(), &peer.url);
        let session = Session::new(
            tmp.path().join("session"),
            tmp.path().join("sessions"),
            Clock::test(None),
        );
        let budget = Arc::new(QuestionBudget::default());
        let full = budget.reserve(QUESTION_BYTES).unwrap();
        lock(&session.state).budget = Some(budget.clone());
        session.attach("view", None).unwrap();
        let accepted = admit(
            &session,
            "view",
            1,
            Task::Prompt("must refuse the question".into()),
            Some(0),
            true,
            None,
            &Launch::capture(&cfg).unwrap(),
        )
        .unwrap();
        let update = finished(&session, "view");
        assert!(update.questions.is_empty());
        assert_eq!(lock(&session.state).question_bytes, 0);
        assert_eq!(update.finished.len(), 1);
        assert_eq!(
            update.finished[0].error.as_deref(),
            Some("RuntimeQuestionLimit")
        );
        assert_eq!(update.finished[0].run, accepted.run);
        assert!(
            lh_testkit::records(&session.path.join(LOG))
                .iter()
                .any(|record| record["type"] == "policy" && record["approval"] == "cancelled")
        );
        drop(full);
        assert!(budget.reserve(QUESTION_BYTES).is_ok());
        assert_eq!(peer.finish().len(), 1);
    }

    #[test]
    fn pending_approval_count_and_bytes_refuse_without_evicting_or_answering() {
        let mut state = State::default();
        let question = |id| Question {
            id,
            run: 1,
            tool_call_id: format!("call-{id}"),
            call: "raw call".into(),
            details: "details".into(),
            child: None,
            why: "why".into(),
        };
        for id in 1..=QUESTIONS as u64 {
            state.question(question(id)).unwrap();
        }
        let bytes = state.question_bytes;
        assert_eq!(
            state.question(question(1000)).unwrap_err().name(),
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
        assert_eq!(
            state.question(huge).unwrap_err().name(),
            "RuntimeQuestionLimit"
        );
        assert!(state.questions.is_empty());
        assert_eq!(state.question_bytes, 0);
    }
}
