//! The owner's driver of one warming lane: the pure [`Lane`] decides, this
//! keeps the replay material, the current key and the client, sends each
//! refresh on its own thread and holds its billing until it is appended.
pub mod request;

use crate::record::Warm;
use lh_core::warming::{Mode, Status};
use lh_engine::warming::{self as policy, Launch};
use lh_host::{cancel::Flag, clock::Clock, http::Client};
use request::Prepared;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::Ordering,
    mpsc::{self, Receiver},
};
use std::thread::JoinHandle;

pub struct Lane {
    clock: Clock,
    inner: Mutex<Inner>,
    /// Told when a refresh finishes, so its owner looks without polling.
    notify: Arc<dyn Fn() + Send + Sync>,
}
struct Job {
    flag: Arc<Flag>,
    handle: JoinHandle<()>,
    result: Receiver<Option<(Warm, bool)>>,
}
struct Inner {
    lane: policy::Lane,
    /// The replay material of the lane's snapshot: never a credential.
    request: Option<Arc<Prepared>>,
    /// The key the last real request carried, attached at send time.
    key: Option<String>,
    /// The client the last real request went through.
    client: Option<Arc<Client>>,
    job: Option<Job>,
    // A completed job must be persisted before another can be started.
    pending: Vec<Warm>,
    /// A worker failed and the user was not told yet: told once per lane.
    unsaid: bool,
    warned: bool,
}
impl Inner {
    /// Carries out what the lane decided: cancel the running refresh, drop
    /// replay material it can no longer use.
    fn settle(&mut self) {
        if self.lane.take_cancel()
            && let Some(job) = &self.job
        {
            job.flag.store(true, Ordering::Release);
        }
        // A running refresh took its own copies; only a real request arms
        // the lane again, and it brings its own.
        if !self.lane.armed() {
            self.request = None;
            self.key = None;
            self.client = None;
        }
    }
    /// Collects an ended job's billing.
    fn collect(&mut self, result: &Receiver<Option<(Warm, bool)>>) {
        match result.try_recv() {
            Ok(Some((record, refreshed))) => {
                self.pending.push(record);
                self.lane.finished(refreshed);
            }
            // Never reached the provider: nothing to bill.
            Ok(None) => self.lane.finished(false),
            Err(_) => {
                self.lane.failed();
                self.worker_failed();
            }
        }
    }
    fn worker_failed(&mut self) {
        self.unsaid |= !self.warned;
        self.warned = true;
    }
}
fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|error| error.into_inner())
}
impl Lane {
    pub fn new(clock: Clock, notify: Arc<dyn Fn() + Send + Sync>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            notify,
            inner: Mutex::new(Inner {
                lane: policy::Lane::new(Mode::Streaming),
                request: None,
                key: None,
                client: None,
                job: None,
                pending: Vec::new(),
                unsaid: false,
                warned: false,
            }),
        })
    }
    /// The policy the accepted work runs by.
    pub fn configure(&self, mode: Mode) {
        self.with(|lane| lane.set_mode(mode));
    }
    fn with(&self, change: impl FnOnce(&mut policy::Lane)) {
        let mut inner = lock(&self.inner);
        change(&mut inner.lane);
        inner.settle();
    }
    pub fn set_active(&self, active: bool) {
        self.with(|lane| lane.set_active(active));
    }
    pub fn invalidate(&self, reason: &str) {
        self.with(|lane| lane.invalidate(reason));
    }
    pub fn stop(&self) {
        self.invalidate("stopped");
    }
    /// The real request just sent, the key it carried and its client.
    pub fn real_request(&self, request: Prepared, key: Option<String>, client: Arc<Client>) {
        let (now, wall) = (self.clock.moment(), self.clock.wall());
        let mut inner = lock(&self.inner);
        inner.lane.real_request(request.snapshot, now, wall);
        inner.request = Some(Arc::new(request));
        inner.key = key;
        inner.client = Some(client);
        inner.settle();
    }
    pub fn real_usage(&self, tokens: Option<u64>) {
        self.with(|lane| lane.real_usage(tokens));
    }
    pub fn capacity(&self, available: bool) {
        self.with(|lane| lane.capacity(available));
    }
    pub fn boundary(&self, end: u64) {
        self.with(|lane| lane.boundary(end));
    }
    /// No transport or join happens on the owner's maintenance thread.
    pub fn tick(
        &self,
        active: bool,
        attached: bool,
        stopping: bool,
        cancelled: bool,
        log_end: Option<u64>,
    ) {
        let now = self.clock.moment();
        let mut inner = lock(&self.inner);
        if let Some(job) = inner.job.take_if(|job| job.handle.is_finished()) {
            // The worker is finished; dropping its handle never joins.
            inner.collect(&job.result);
        }
        let seen = policy::Tick {
            active,
            attached,
            stopping,
            cancelled,
            log_end,
            pending: !inner.pending.is_empty(),
        };
        let launch = inner.lane.tick(now, seen);
        inner.settle();
        if let Some(launch) = launch {
            self.launch(&mut inner, launch);
        }
    }
    fn launch(&self, inner: &mut Inner, launch: Launch) {
        let (Some(request), Some(client)) = (inner.request.clone(), inner.client.clone()) else {
            inner.lane.unavailable();
            return;
        };
        let key = inner.key.clone();
        let flag = Arc::new(Flag::new(false));
        let worker_flag = flag.clone();
        let (send, result) = mpsc::sync_channel(1);
        let notify = self.notify.clone();
        let handle = std::thread::Builder::new()
            .name("cache-warm".into())
            .spawn(move || {
                let result = request.send(key.as_deref(), launch.phase, &client, &worker_flag);
                let _ = send.send(result);
                notify();
            });
        match handle {
            Ok(handle) => {
                inner.job = Some(Job {
                    flag,
                    handle,
                    result,
                })
            }
            Err(_) => inner.lane.unavailable(),
        }
    }
    pub fn status(&self) -> Status {
        lock(&self.inner).lane.status().clone()
    }
    /// Whether an idle refresh may launch at the next tick: only then does
    /// the owner look at the log for another writer's changes.
    pub fn due(&self) -> bool {
        lock(&self.inner).lane.due(self.clock.moment())
    }
    /// How long until a tick can change something; `None` while nothing is
    /// timed. Call it after a tick.
    pub fn next_tick(&self) -> Option<std::time::Duration> {
        let now = self.clock.moment();
        let ms = lock(&self.inner).lane.next_tick(now)?;
        Some(std::time::Duration::from_millis(ms))
    }
    /// A running refresh holds the owner; billing it finished never does:
    /// the owner appends it once, and drops it if the log refuses.
    pub fn retained(&self) -> bool {
        lock(&self.inner).job.is_some()
    }
    /// Billing as if refreshes had finished, for tests.
    #[cfg(test)]
    pub(crate) fn pend(&self, records: Vec<Warm>) {
        lock(&self.inner).pending.extend(records);
    }
    /// A running refresh whose worker panics, for tests.
    #[cfg(test)]
    pub(crate) fn panicking(&self) {
        let (send, result) = mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let _keep = send;
            panic!("synthetic refresh panic");
        });
        let flag = Arc::new(Flag::new(false));
        lock(&self.inner).job = Some(Job {
            flag,
            handle,
            result,
        });
    }
    /// The finished refreshes' billing, to append; the lane forgets it.
    pub fn take_records(&self) -> Vec<Warm> {
        let mut inner = lock(&self.inner);
        if let Some(job) = inner.job.take_if(|job| job.handle.is_finished()) {
            inner.collect(&job.result);
        }
        std::mem::take(&mut inner.pending)
    }
    /// The active writer calls this outside owner locks, before its Done:
    /// the billing it then takes includes the joined refresh's. A worker
    /// that failed is said once, as a warning: it never fails the turn.
    pub fn finish_active(&self) -> (Vec<Warm>, Option<String>) {
        let warning = self.join_active();
        (self.take_records(), warning)
    }
    /// Cancels and joins the running refresh, leaving its billing pending.
    /// Waiting here cannot lose a capped or cancelled request's billing at
    /// the writer handoff. The warning for a worker that failed, once.
    pub fn join_active(&self) -> Option<String> {
        let job = {
            let mut inner = lock(&self.inner);
            inner.lane.finish();
            inner.settle();
            inner.job.take()
        };
        let mut inner = match job {
            Some(job) => {
                let joined = job.handle.join();
                let mut inner = lock(&self.inner);
                inner.collect(&job.result);
                if joined.is_err() {
                    inner.worker_failed();
                }
                inner.settle();
                inner
            }
            None => lock(&self.inner),
        };
        std::mem::take(&mut inner.unsaid)
            .then(|| "cache warming failed: WarmingWorkerFailed".into())
    }
}

#[cfg(test)]
mod tests;
