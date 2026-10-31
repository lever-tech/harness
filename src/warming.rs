//! One bounded, owner-managed replay lane. Only the real turn changes the
//! snapshot or its safety horizon; refreshes never enter conversation history.
pub mod request;

use crate::record::Warm;
use lh_core::error::{Error, Result};
use lh_core::usage::Usage;
use lh_core::warming::{self, Action, Mode, Phase, State, Status};
use lh_host::{cancel::Flag, clock::Clock, config::Config, http::Client};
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
struct Snapshot {
    request: Arc<Prepared>,
    tokens: Option<u64>,
    generation: u64,
}
struct Job {
    flag: Arc<Flag>,
    handle: JoinHandle<()>,
    result: Receiver<(Warm, bool)>,
    generation: u64,
    started_ms: u64,
    fallback: Warm,
}
struct Inner {
    mode: Mode,
    client: Option<Arc<Client>>,
    snapshot: Option<Snapshot>,
    generation: u64,
    real_at_ms: u64,
    /// The wall clock at `real_at_ms`, so the next refresh's wall time is
    /// the same number at every tick.
    real_wall_ms: u64,
    refreshed_at_ms: u64,
    next_at_ms: Option<u64>,
    expected_end: Option<u64>,
    active: bool,
    real_busy: bool,
    finishing: bool,
    blocked: bool,
    job: Option<Job>,
    // A completed job must be persisted before another can be started.
    pending: Vec<Warm>,
    capacity: bool,
    status: Status,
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
                mode: Mode::Streaming,
                client: None,
                snapshot: None,
                generation: 0,
                real_at_ms: 0,
                real_wall_ms: 0,
                refreshed_at_ms: 0,
                next_at_ms: None,
                expected_end: None,
                active: false,
                real_busy: false,
                finishing: false,
                blocked: false,
                job: None,
                pending: Vec::new(),
                capacity: false,
                status: Status::default(),
            }),
        })
    }
    pub fn configure(&self, cfg: &Config) -> Result<()> {
        let client = Client::with_environment(
            cfg.file.ca_file.as_deref(),
            cfg.file.proxy_env,
            cfg.variables.as_slice(),
            self.clock.clone(),
        )?;
        self.invalidate("waiting for real request");
        let mut inner = lock(&self.inner);
        inner.mode = cfg.file.cache_warming;
        inner.client = Some(Arc::new(client));
        Ok(())
    }
    pub fn set_active(&self, active: bool) {
        let mut inner = lock(&self.inner);
        if inner.active && !active {
            cancel_job(&inner);
        }
        inner.active = active;
        if !active {
            inner.finishing = false;
            if inner.mode != Mode::Idle {
                inner.snapshot = None;
                inner.next_at_ms = None;
            }
        }
    }
    pub fn invalidate(&self, reason: &str) {
        let mut inner = lock(&self.inner);
        cancel_job(&inner);
        inner.generation = inner.generation.wrapping_add(1);
        inner.snapshot = None;
        inner.next_at_ms = None;
        inner.real_busy = false;
        inner.status = Status::inactive(reason);
    }
    pub fn stop(&self) {
        self.invalidate("stopped");
    }
    /// Every snapshot is the actual final request, including its auth identity.
    /// Replacing it cancels (but never forgets the billing of) an older refresh.
    pub fn real_request(&self, request: Prepared) {
        let mut inner = lock(&self.inner);
        cancel_job(&inner);
        if inner.mode == Mode::Off {
            inner.snapshot = None;
            inner.status = Status::inactive("disabled");
            return;
        }
        inner.finishing = false;
        inner.generation = inner.generation.wrapping_add(1);
        let generation = inner.generation;
        inner.expected_end = Some(request.source);
        inner.snapshot = Some(Snapshot {
            request: Arc::new(request),
            tokens: None,
            generation,
        });
        inner.real_at_ms = self.clock.moment().millis();
        inner.real_wall_ms = self.clock.wall_ms();
        inner.refreshed_at_ms = inner.real_at_ms;
        inner.next_at_ms = None;
        inner.real_busy = true;
        inner.blocked = false;
        inner.status = Status::inactive("real request in progress");
    }
    pub fn real_usage(&self, usage: Option<Usage>) {
        let mut inner = lock(&self.inner);
        inner.real_busy = false;
        let Some(snapshot) = inner.snapshot.as_mut() else {
            return;
        };
        snapshot.tokens = usage
            .map(|usage| usage.prompt_tokens)
            .filter(|tokens| *tokens > 0);
        let delay = snapshot.request.ttl_s.and_then(warming::delay_ms);
        inner.next_at_ms = delay.map(|delay| inner.real_at_ms.saturating_add(delay));
    }
    /// Known local appends advance provenance; external changes do not.
    pub fn capacity(&self, available: bool) {
        lock(&self.inner).capacity = available;
    }
    pub fn boundary(&self, end: u64) {
        lock(&self.inner).expected_end = Some(end);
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
        let now = self.clock.moment().millis();
        let mut inner = lock(&self.inner);
        collect(&mut inner, now);
        if inner
            .job
            .as_ref()
            .is_some_and(|job| now.saturating_sub(job.started_ms) >= 30_000)
        {
            cancel_job(&inner);
        }
        inner.active = active;
        if inner.finishing && active {
            inner.status = Status::inactive("writer handoff");
            return;
        }
        if !active {
            inner.finishing = false;
        }
        if stopping || cancelled || (!active && !attached) {
            cancel_job(&inner);
            inner.status = Status::inactive(if stopping {
                "stopped"
            } else if cancelled {
                "cancelled"
            } else {
                "no attached views"
            });
            return;
        }
        // The active writer holds the session lock and publishes each append.
        // Idle, the owner looks at the log only when a refresh is due: one
        // another writer changed is not this lane's to warm.
        if !active
            && inner.expected_end.is_some()
            && log_end.is_some_and(|end| Some(end) != inner.expected_end)
        {
            cancel_job(&inner);
            inner.snapshot = None;
            inner.next_at_ms = None;
            inner.status = Status::inactive("session changed");
            return;
        }
        if inner.mode == Mode::Off || (!active && inner.mode != Mode::Idle) {
            cancel_job(&inner);
            inner.status = Status::inactive(if inner.mode == Mode::Off {
                "disabled"
            } else {
                "idle warming disabled"
            });
            return;
        }
        if !inner.capacity {
            inner.status = Status::inactive("insufficient log capacity for billing");
            return;
        }
        if inner.real_busy {
            inner.status = Status::inactive("real request in progress");
            return;
        }
        if inner.job.is_some() {
            inner.status.state = State::Refreshing;
            return;
        }
        if !inner.pending.is_empty() {
            inner.status = Status::inactive("persisting refresh usage");
            return;
        }
        if inner.blocked {
            return;
        }
        let Some(snapshot) = inner.snapshot.as_ref() else {
            return;
        };
        let Some(ttl) = snapshot.request.ttl_s else {
            inner.status = Status::inactive("cache lifetime unknown");
            inner.snapshot = None;
            return;
        };
        let Some(delay) = warming::delay_ms(ttl) else {
            inner.status = Status::inactive("cache lifetime too short");
            inner.snapshot = None;
            return;
        };
        let phase = if active {
            Phase::Streaming
        } else {
            Phase::Idle
        };
        let horizon = if active {
            warming::ACTIVE_LIMIT_MS
        } else {
            warming::IDLE_LIMIT_MS
        };
        if now.saturating_sub(inner.real_at_ms) >= horizon {
            inner.status = Status::inactive("real-request safety horizon reached");
            inner.snapshot = None;
            return;
        }
        if now.saturating_sub(inner.refreshed_at_ms) >= u64::from(ttl) * 1000 {
            inner.status = Status::inactive("cache lifetime elapsed");
            inner.snapshot = None;
            return;
        }
        let Some(tokens) = snapshot.tokens else {
            inner.status = Status::inactive("prompt usage unknown");
            return;
        };
        let decision = warming::evaluate(
            tokens,
            snapshot.request.cost,
            phase,
            snapshot.request.explicit_writes,
        );
        let next = inner
            .next_at_ms
            .unwrap_or(inner.refreshed_at_ms.saturating_add(delay));
        let eligible = decision.action == Action::Warm;
        inner.status = Status {
            state: if eligible {
                State::Scheduled
            } else {
                State::Inactive
            },
            reason: (!eligible).then(|| {
                if decision.economics_available {
                    "uneconomic"
                } else {
                    "cache prices unknown"
                }
                .into()
            }),
            next_at_ms: eligible.then(|| {
                (inner.real_wall_ms).saturating_add(next.saturating_sub(inner.real_at_ms))
            }),
            decision: Some(decision),
        };
        if !eligible || now < next {
            return;
        }
        let snapshot = inner.snapshot.as_ref().expect("evaluated snapshot");
        let prepared = snapshot.request.clone();
        let generation = snapshot.generation;
        let Some(client) = inner.client.clone() else {
            return;
        };
        let fallback = Warm {
            at_ms: self.clock.wall_ms(),
            phase,
            source: prepared.source,
            exchange: crate::record::Attempt {
                attempt: 1,
                error: Some("WarmingWorkerFailed".into()),
                body_sha256: prepared.sha256.clone(),
                ..crate::record::Attempt::default()
            },
        };
        let flag = Arc::new(Flag::new(false));
        let worker_flag = flag.clone();
        let (send, result) = mpsc::sync_channel(1);
        let notify = self.notify.clone();
        let handle = std::thread::Builder::new()
            .name("cache-warm".into())
            .spawn(move || {
                let result = request::execute(&prepared, phase, &client, &worker_flag);
                let _ = send.send(result);
                notify();
            });
        match handle {
            Ok(handle) => {
                inner.job = Some(Job {
                    flag,
                    handle,
                    result,
                    generation,
                    started_ms: now,
                    fallback,
                });
                inner.status.state = State::Refreshing;
                inner.status.next_at_ms = None;
            }
            Err(_) => {
                inner.blocked = true;
                inner.status = Status::inactive("refresh worker unavailable");
            }
        }
    }
    pub fn status(&self) -> Status {
        lock(&self.inner).status.clone()
    }
    /// Whether an idle refresh may launch at the next tick: only then does
    /// the owner look at the log for another writer's changes.
    pub fn due(&self) -> bool {
        let inner = lock(&self.inner);
        let now = self.clock.moment().millis();
        !inner.active
            && inner.job.is_none()
            && inner.snapshot.is_some()
            && inner.next_at_ms.is_none_or(|at| now >= at)
    }
    /// How long until a tick can change something: a refresh falls due, a
    /// refresh outlives its bound, or the snapshot's horizon or cache
    /// lifetime ends. `None` while nothing is timed. Call it after a tick.
    pub fn next_tick(&self) -> Option<std::time::Duration> {
        let inner = lock(&self.inner);
        let now = self.clock.moment().millis();
        let mut due: Vec<u64> = Vec::new();
        if let Some(job) = &inner.job {
            due.push(job.started_ms.saturating_add(30_000));
        }
        if let Some(snapshot) = &inner.snapshot
            && !inner.blocked
        {
            if let Some(ttl) = snapshot.request.ttl_s {
                due.push(inner.refreshed_at_ms.saturating_add(u64::from(ttl) * 1000));
                if let Some(delay) = warming::delay_ms(ttl) {
                    due.push(
                        (inner.next_at_ms).unwrap_or(inner.refreshed_at_ms.saturating_add(delay)),
                    );
                }
            }
            let horizon = match inner.active {
                true => warming::ACTIVE_LIMIT_MS,
                false => warming::IDLE_LIMIT_MS,
            };
            due.push(inner.real_at_ms.saturating_add(horizon));
        }
        // What is due already, the tick before this looked at; a moment it
        // put off waits for the change that unblocks it, never a spin.
        let at = due.into_iter().filter(|at| *at > now).min()?;
        Some(std::time::Duration::from_millis(at - now))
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
    /// The finished refreshes' billing, to append; the lane forgets it.
    pub fn take_records(&self) -> Vec<Warm> {
        let mut inner = lock(&self.inner);
        collect(&mut inner, self.clock.moment().millis());
        std::mem::take(&mut inner.pending)
    }
    /// The active writer calls this outside owner locks, before its Done:
    /// the billing it then takes includes the joined refresh's.
    pub fn finish_active(&self) -> Result<Vec<Warm>> {
        self.join_active()?;
        Ok(self.take_records())
    }
    /// Cancels and joins the running refresh, leaving its billing pending.
    /// Cancellation is separate from user work. Waiting here cannot lose a
    /// capped/cancelled request's observed billing at the writer handoff.
    pub fn join_active(&self) -> Result<()> {
        let job = {
            let mut inner = lock(&self.inner);
            cancel_job(&inner);
            inner.active = false;
            inner.real_busy = false;
            inner.finishing = true;
            inner.job.take()
        };
        if let Some(job) = job {
            let joined = job.handle.join();
            let mut inner = lock(&self.inner);
            if let Ok((record, refreshed)) = job.result.try_recv() {
                complete(
                    &mut inner,
                    job.generation,
                    record,
                    refreshed,
                    job.started_ms,
                );
            } else {
                worker_failed(&mut inner, job.generation, job.fallback);
            }
            joined.map_err(|_| Error::new("WarmingWorkerFailed"))?;
        }
        Ok(())
    }
}
fn cancel_job(inner: &Inner) {
    if let Some(job) = &inner.job {
        job.flag.store(true, Ordering::Release);
    }
}
fn collect(inner: &mut Inner, _now: u64) {
    if !inner
        .job
        .as_ref()
        .is_some_and(|job| job.handle.is_finished())
    {
        return;
    }
    let job = inner.job.take().expect("finished job");
    if let Ok((record, refreshed)) = job.result.try_recv() {
        complete(inner, job.generation, record, refreshed, job.started_ms);
    } else {
        worker_failed(inner, job.generation, job.fallback);
    }
    // The worker is finished; dropping its handle never joins under owner locks.
}
fn complete(inner: &mut Inner, generation: u64, record: Warm, refreshed: bool, now: u64) {
    inner.pending.push(record);
    if generation != inner.generation {
        return;
    }
    if refreshed {
        inner.refreshed_at_ms = now;
        inner.next_at_ms = inner
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.request.ttl_s)
            .and_then(warming::delay_ms)
            .map(|delay| now.saturating_add(delay));
    } else {
        inner.blocked = true;
        inner.status = Status::inactive("refresh failed; waiting for real request");
        inner.snapshot = None;
    }
}

fn worker_failed(inner: &mut Inner, generation: u64, fallback: Warm) {
    inner.pending.push(fallback);
    if generation == inner.generation {
        inner.blocked = true;
        inner.snapshot = None;
        inner.next_at_ms = None;
        inner.status = Status::inactive("refresh worker failed");
    }
}

#[cfg(test)]
mod tests;
