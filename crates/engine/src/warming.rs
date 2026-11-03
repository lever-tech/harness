//! Cache warming as a value: whether a replay of the last real request pays
//! for itself, and the lane that schedules replays. The host supplies time,
//! token counts and prices, sends each refresh and keeps its billing;
//! nothing here waits, sends or holds a request body or credential.
use lh_core::time::{Moment, Wall};
use lh_core::usage::Cost;
use lh_core::warming::{Action, Decision, MIN_EXPECTED_SAVINGS, Mode, Phase, State, Status};

/// Maximum warming windows, measured by the host from real request activity.
pub const ACTIVE_LIMIT_MS: u64 = 3_600_000;
pub const IDLE_LIMIT_MS: u64 = 1_800_000;
/// Compare one cached refresh (plus one output token) with the incremental
/// cost of a future cache miss. Explicit-write providers need a known write
/// price; implicit caches use a positive write price when present, else input.
pub fn evaluate(
    prompt_tokens: u64,
    cost: Option<Cost>,
    phase: Phase,
    explicit_writes: bool,
) -> Decision {
    let mut decision = Decision {
        phase,
        warm_cost: 0.0,
        miss_cost: 0.0,
        continuation_probability: match phase {
            Phase::Streaming => 1.0,
            Phase::Idle => 0.15,
        },
        expected_savings: 0.0,
        economics_available: false,
        action: Action::Stop,
    };
    let Some(cost) = cost else {
        return decision;
    };
    if prompt_tokens == 0 || !cost.valid() {
        return decision;
    }
    let rates = cost.rates(prompt_tokens);
    let Some(read) = rates.cache_read_usd_per_million else {
        return decision;
    };
    let cold = if explicit_writes {
        let Some(write) = rates.cache_write_usd_per_million else {
            return decision;
        };
        write
    } else {
        rates
            .cache_write_usd_per_million
            .filter(|write| *write > 0.0)
            .unwrap_or(rates.input_usd_per_million)
    };
    let output = rates.output_usd_per_million;
    if cold == 0.0 && read == 0.0 && output == 0.0 {
        return decision;
    }
    // Cost::valid bounds every selected rate, so even u64::MAX tokens leave
    // these calculations finite. No unselected long-context rate is reused.
    let millions = prompt_tokens as f64 / 1_000_000.0;
    let hit = millions * read;
    decision.warm_cost = hit + output / 1_000_000.0;
    decision.miss_cost = (millions * cold - hit).max(0.0);
    decision.expected_savings =
        decision.continuation_probability * decision.miss_cost - decision.warm_cost;
    decision.economics_available = true;
    if decision.expected_savings >= MIN_EXPECTED_SAVINGS {
        decision.action = Action::Warm;
    }
    decision
}

/// Refresh at 90% of the lifetime, with at least ten seconds before expiry.
/// Lifetimes too short to leave that margin cannot be scheduled.
pub fn delay_ms(ttl_s: u32) -> Option<u64> {
    let ttl_ms = u64::from(ttl_s) * 1000;
    let latest = ttl_ms.checked_sub(10_000)?;
    (latest > 0).then_some((ttl_ms * 9 / 10).min(latest))
}

/// What scheduling a replay needs of the real request it repeats: its cache
/// lifetime, prices, cache kind and where in the log it was sent. Never its
/// body or credential, which stay with the host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Snapshot {
    pub ttl_s: u32,
    pub cost: Cost,
    pub explicit_writes: bool,
    pub source: u64,
}

/// What the host saw at a tick: whether a turn writes, whether anyone
/// watches, whether the owner stops or the run was cancelled, where the log
/// ends (`None` when it did not look), and whether billing waits to be
/// appended.
#[derive(Clone, Copy, Debug, Default)]
pub struct Tick {
    pub active: bool,
    pub attached: bool,
    pub stopping: bool,
    pub cancelled: bool,
    pub log_end: Option<u64>,
    pub pending: bool,
}

/// A refresh the host is to send now, for the snapshot of `generation`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Launch {
    pub generation: u64,
    pub phase: Phase,
}

#[derive(Clone, Copy, Debug)]
struct Running {
    generation: u64,
    started: u64,
}

/// One bounded replay lane. Only a real request changes the snapshot or its
/// safety horizon; refreshes never enter conversation history. Times are
/// the host's monotonic milliseconds, except the wall time a status shows,
/// which is fixed when the real request is sent.
#[derive(Debug)]
pub struct Lane {
    mode: Mode,
    snapshot: Option<Snapshot>,
    tokens: Option<u64>,
    generation: u64,
    real_at: u64,
    real_wall: u64,
    refreshed_at: u64,
    next_at: Option<u64>,
    expected_end: Option<u64>,
    active: bool,
    /// The run waits on a user or its children: busy, yet not active.
    paused: bool,
    real_busy: bool,
    finishing: bool,
    blocked: bool,
    /// What the refreshes launched since the real request are expected to
    /// cost, in USD: together they never cost more than the miss they avoid.
    spent: f64,
    running: Option<Running>,
    cancel: bool,
    status: Status,
}
impl Lane {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            snapshot: None,
            tokens: None,
            generation: 0,
            real_at: 0,
            real_wall: 0,
            refreshed_at: 0,
            next_at: None,
            expected_end: None,
            active: false,
            paused: false,
            real_busy: false,
            finishing: false,
            blocked: false,
            spent: 0.0,
            running: None,
            cancel: false,
            status: Status::default(),
        }
    }
    pub fn mode(&self) -> Mode {
        self.mode
    }
    /// A new policy starts over: it waits for the next real request.
    pub fn set_mode(&mut self, mode: Mode) {
        self.invalidate("waiting for real request");
        self.mode = mode;
    }
    pub fn status(&self) -> &Status {
        &self.status
    }
    /// Whether a snapshot may still be replayed; the host drops its replay
    /// material when not.
    pub fn armed(&self) -> bool {
        self.snapshot.is_some()
    }
    /// Whether the running refresh is to be cancelled: asked once.
    pub fn take_cancel(&mut self) -> bool {
        std::mem::take(&mut self.cancel)
    }
    pub fn running(&self) -> bool {
        self.running.is_some()
    }
    fn cancel(&mut self) {
        self.cancel |= self.running.is_some();
    }
    /// Whether the run it warms for is executing its own work.
    pub fn active(&self) -> bool {
        self.active
    }
    /// The run pauses, or resumes, its own work (W03).
    pub fn pause(&mut self, paused: bool) {
        self.set_active(!paused);
        self.paused = paused;
    }
    pub fn set_active(&mut self, active: bool) {
        self.paused = false;
        if self.active && !active {
            self.cancel();
        }
        self.active = active;
        if !active {
            self.finishing = false;
            if self.mode != Mode::Idle {
                self.snapshot = None;
                self.next_at = None;
            }
        }
    }
    pub fn invalidate(&mut self, reason: &str) {
        self.cancel();
        self.generation = self.generation.wrapping_add(1);
        self.snapshot = None;
        self.next_at = None;
        self.real_busy = false;
        self.status = Status::inactive(reason);
    }
    /// The real request just sent: it replaces the snapshot, cancels (but
    /// never forgets the billing of) an older refresh, and opens a new
    /// horizon and spend budget.
    pub fn real_request(&mut self, snapshot: Snapshot, now: Moment, wall: Wall) {
        self.cancel();
        if self.mode == Mode::Off {
            self.snapshot = None;
            self.status = Status::inactive("disabled");
            return;
        }
        self.finishing = false;
        self.generation = self.generation.wrapping_add(1);
        self.expected_end = Some(snapshot.source);
        self.snapshot = Some(snapshot);
        self.tokens = None;
        self.real_at = now.millis();
        self.real_wall = wall.millis();
        self.refreshed_at = self.real_at;
        self.next_at = None;
        self.real_busy = true;
        self.blocked = false;
        self.spent = 0.0;
        self.status = Status::inactive("real request in progress");
    }
    /// The prompt tokens the real request's terminal accounting reported.
    pub fn real_usage(&mut self, tokens: Option<u64>) {
        self.real_busy = false;
        let Some(snapshot) = self.snapshot else {
            return;
        };
        self.tokens = tokens.filter(|tokens| *tokens > 0);
        self.next_at = delay_ms(snapshot.ttl_s).map(|delay| self.real_at.saturating_add(delay));
    }
    /// Known local appends advance provenance; external changes do not.
    pub fn boundary(&mut self, end: u64) {
        self.expected_end = Some(end);
    }
    /// The writer hands off: the running refresh is cancelled, and none
    /// starts until the turn is inactive.
    pub fn finish(&mut self) {
        self.cancel();
        self.active = false;
        self.real_busy = false;
        self.finishing = true;
    }
    /// The status at `now`, and the refresh to send if one is due.
    pub fn tick(&mut self, now: Moment, mut seen: Tick) -> Option<Launch> {
        let now = now.millis();
        seen.active &= !self.paused;
        self.active = seen.active;
        if self.finishing && seen.active {
            self.status = Status::inactive("writer handoff");
            return None;
        }
        if !seen.active {
            self.finishing = false;
        }
        if seen.stopping || seen.cancelled || (!seen.active && !seen.attached) {
            self.cancel();
            self.status = Status::inactive(if seen.stopping {
                "stopped"
            } else if seen.cancelled {
                "cancelled"
            } else {
                "no attached views"
            });
            return None;
        }
        // The active writer publishes each append. Idle, the owner looks at
        // the log only when a refresh is due: one another writer changed is
        // not this lane's to warm.
        if !seen.active
            && self.expected_end.is_some()
            && seen
                .log_end
                .is_some_and(|end| Some(end) != self.expected_end)
        {
            self.cancel();
            self.snapshot = None;
            self.next_at = None;
            self.status = Status::inactive("session changed");
            return None;
        }
        if self.mode == Mode::Off || (!seen.active && self.mode != Mode::Idle) {
            self.cancel();
            self.status = Status::inactive(if self.mode == Mode::Off {
                "disabled"
            } else {
                "idle warming disabled"
            });
            return None;
        }
        if self.real_busy {
            self.status = Status::inactive("real request in progress");
            return None;
        }
        if self.running.is_some() {
            self.status.state = State::Refreshing;
            return None;
        }
        if seen.pending {
            self.status = Status::inactive("persisting refresh usage");
            return None;
        }
        if self.blocked {
            return None;
        }
        let snapshot = self.snapshot?;
        let Some(delay) = delay_ms(snapshot.ttl_s) else {
            return self.stop("cache lifetime too short");
        };
        let (phase, horizon) = match seen.active {
            true => (Phase::Streaming, ACTIVE_LIMIT_MS),
            false => (Phase::Idle, IDLE_LIMIT_MS),
        };
        if now.saturating_sub(self.real_at) >= horizon {
            return self.stop("real-request safety horizon reached");
        }
        if now.saturating_sub(self.refreshed_at) >= u64::from(snapshot.ttl_s) * 1000 {
            return self.stop("cache lifetime elapsed");
        }
        let Some(tokens) = self.tokens else {
            self.status = Status::inactive("prompt usage unknown");
            return None;
        };
        let decision = evaluate(tokens, Some(snapshot.cost), phase, snapshot.explicit_writes);
        if decision.action == Action::Warm && !affordable(&decision, self.spent) {
            return self.stop("refresh budget spent");
        }
        let next = (self.next_at).unwrap_or(self.refreshed_at.saturating_add(delay));
        let eligible = decision.action == Action::Warm;
        let reason = match decision.economics_available {
            true => "uneconomic",
            false => "cache prices unknown",
        };
        self.status = Status {
            state: if eligible {
                State::Scheduled
            } else {
                State::Inactive
            },
            reason: (!eligible).then(|| reason.into()),
            next_at_ms: eligible.then(|| {
                self.real_wall
                    .saturating_add(next.saturating_sub(self.real_at))
            }),
            decision: Some(decision.clone()),
        };
        if !eligible || now < next {
            return None;
        }
        self.spent += decision.warm_cost;
        self.running = Some(Running {
            generation: self.generation,
            started: now,
        });
        self.status.state = State::Refreshing;
        self.status.next_at_ms = None;
        Some(Launch {
            generation: self.generation,
            phase,
        })
    }
    fn stop(&mut self, reason: &str) -> Option<Launch> {
        self.status = Status::inactive(reason);
        self.snapshot = None;
        None
    }
    /// The host could not start the refresh it was told to send.
    pub fn unavailable(&mut self) {
        self.running = None;
        self.blocked = true;
        self.status = Status::inactive("refresh worker unavailable");
    }
    /// The running refresh ended; `refreshed` when its terminal accounting
    /// confirmed the cache. A stale one changes nothing of its replacement.
    pub fn finished(&mut self, refreshed: bool) {
        let Some(running) = self.running.take() else {
            return;
        };
        if running.generation != self.generation {
            return;
        }
        if refreshed {
            self.refreshed_at = running.started;
            self.next_at = (self.snapshot)
                .and_then(|snapshot| delay_ms(snapshot.ttl_s))
                .map(|delay| running.started.saturating_add(delay));
        } else {
            self.blocked = true;
            self.status = Status::inactive("refresh failed; waiting for real request");
            self.snapshot = None;
        }
    }
    /// The running refresh's worker ended without a result.
    pub fn failed(&mut self) {
        let Some(running) = self.running.take() else {
            return;
        };
        if running.generation == self.generation {
            self.blocked = true;
            self.snapshot = None;
            self.next_at = None;
            self.status = Status::inactive("refresh worker failed");
        }
    }
    /// Whether an idle refresh may launch at the next tick: only then does
    /// the owner look at the log for another writer's changes.
    pub fn due(&self, now: Moment) -> bool {
        !self.active
            && self.running.is_none()
            && self.snapshot.is_some()
            && self.next_at.is_none_or(|at| now.millis() >= at)
    }
    /// Milliseconds until a tick can change something: a refresh falls
    /// due, or the snapshot's horizon or cache lifetime ends. `None` while
    /// nothing is timed. Ask after a tick.
    pub fn next_tick(&self, now: Moment) -> Option<u64> {
        let now = now.millis();
        let snapshot = self.snapshot.filter(|_| !self.blocked)?;
        let horizon = match self.active {
            true => ACTIVE_LIMIT_MS,
            false => IDLE_LIMIT_MS,
        };
        let ttl = u64::from(snapshot.ttl_s) * 1000;
        let due = delay_ms(snapshot.ttl_s)
            .map(|delay| (self.next_at).unwrap_or(self.refreshed_at.saturating_add(delay)));
        // What is due already, the tick before this looked at; a moment it
        // put off waits for the change that unblocks it, never a spin.
        [
            Some(self.refreshed_at.saturating_add(ttl)),
            due,
            Some(self.real_at.saturating_add(horizon)),
        ]
        .into_iter()
        .flatten()
        .filter(|at| *at > now)
        .min()
        .map(|at| at - now)
    }
}

/// Whether one more refresh keeps all of them since the real request within
/// what the miss they avoid is expected to cost, less the margin.
fn affordable(decision: &Decision, spent: f64) -> bool {
    // p·miss − warm ≥ margin, as `evaluate` asks of the first, with all
    // that is spent already added to warm.
    decision.expected_savings - spent >= MIN_EXPECTED_SAVINGS
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::{
        json::Int,
        usage::{Above, dollars},
    };

    /// The test rates: $4 in, $20 out, with the given cache read and write.
    fn cost(read: Option<f64>, write: Option<f64>) -> Cost {
        Cost {
            input_usd_per_million: 4.0,
            output_usd_per_million: 20.0,
            cache_read_usd_per_million: read,
            cache_write_usd_per_million: write,
            above: None,
        }
    }
    fn prices() -> Cost {
        cost(Some(0.2), Some(8.0))
    }
    /// A long-context tier above `tokens`, $40 out.
    fn above(tokens: u32, input: f64, read: Option<f64>, write: Option<f64>) -> Option<Above> {
        let (output_usd_per_million, tokens) = (40.0, Int(tokens));
        Some(Above {
            tokens,
            input_usd_per_million: input,
            output_usd_per_million,
            cache_read_usd_per_million: read,
            cache_write_usd_per_million: write,
        })
    }
    /// A streaming decision with a known price.
    fn eval(tokens: u64, cost: Cost, explicit: bool) -> Decision {
        evaluate(tokens, Some(cost), Phase::Streaming, explicit)
    }

    fn close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
    }

    fn unavailable(decision: Decision) {
        assert!(!decision.economics_available, "{decision:?}");
        assert_eq!(decision.action, Action::Stop);
        assert_eq!(decision.warm_cost, 0.0);
        assert_eq!(decision.miss_cost, 0.0);
        assert_eq!(decision.expected_savings, 0.0);
        assert!(serde_json::to_value(decision).is_ok());
    }

    const SOURCE: u64 = 128;
    const TOKENS: u64 = 100_000;
    const DELAY_MS: u64 = 3_240_000;
    const WALL: u64 = 1_700_000_000_000;

    fn snapshot() -> Snapshot {
        let mut cost = cost(Some(0.1), None);
        cost.input_usd_per_million = 20.0;
        let (ttl_s, explicit_writes, source) = (3600, false, SOURCE);
        Snapshot {
            ttl_s,
            cost,
            explicit_writes,
            source,
        }
    }
    fn at(ms: u64) -> Moment {
        Moment::from_millis(ms)
    }
    fn seen(active: bool) -> Tick {
        let attached = true;
        Tick {
            active,
            attached,
            ..Tick::default()
        }
    }
    fn request(lane: &mut Lane, snapshot: Snapshot, ms: u64) {
        lane.real_request(snapshot, at(ms), Wall::from_millis(WALL));
    }
    fn ready(mode: Mode) -> Lane {
        let mut lane = Lane::new(mode);
        request(&mut lane, snapshot(), 0);
        lane.real_usage(Some(TOKENS));
        lane
    }
    fn inactive(lane: &Lane, reason: &str) {
        let status = lane.status();
        assert_eq!(status.state, State::Inactive, "{status:?}");
        assert_eq!(status.reason.as_deref(), Some(reason));
        assert_eq!(status.next_at_ms, None);
    }
    fn scheduled(lane: &Lane) {
        assert_eq!(lane.status().state, State::Scheduled, "{:?}", lane.status());
    }

    #[test]
    fn streaming_schedules_only_after_real_usage_and_idle_is_opt_in() {
        let mut lane = Lane::new(Mode::Streaming);
        request(&mut lane, snapshot(), 0);
        assert_eq!(lane.tick(at(DELAY_MS), seen(true)), None);
        inactive(&lane, "real request in progress");
        lane.real_usage(Some(TOKENS));
        assert_eq!(lane.tick(at(DELAY_MS - 1), seen(true)), None);
        let status = lane.status().clone();
        assert_eq!(status.state, State::Scheduled);
        assert_eq!(status.next_at_ms, Some(WALL + DELAY_MS));
        let decision = status.decision.unwrap();
        assert_eq!(decision.phase, Phase::Streaming);
        assert!(decision.expected_savings >= MIN_EXPECTED_SAVINGS);
        lane.tick(at(0), seen(false));
        inactive(&lane, "idle warming disabled");
        let mut lane = ready(Mode::Idle);
        lane.tick(at(0), seen(false));
        scheduled(&lane);
        let decision = lane.status().decision.clone().unwrap();
        let idle = (decision.phase, decision.continuation_probability);
        assert_eq!(idle, (Phase::Idle, 0.15));
        let launch = lane.tick(at(DELAY_MS), seen(true)).unwrap();
        assert_eq!(launch.phase, Phase::Streaming);
        assert_eq!(lane.status().state, State::Refreshing);
        assert!(lane.running());
    }

    /// W03: a run waiting on an approval or its children stays inactive
    /// although its owner is busy; no streaming refresh is paid for.
    #[test]
    fn a_paused_run_is_not_warmed_while_its_owner_is_busy() {
        let mut lane = ready(Mode::Streaming);
        lane.set_active(true);
        lane.pause(true);
        assert_eq!(lane.tick(at(DELAY_MS), seen(true)), None);
        assert!(!lane.active());
        inactive(&lane, "idle warming disabled");
        lane.pause(false);
        lane.tick(at(DELAY_MS), seen(true));
        assert!(lane.active());
    }

    #[test]
    fn off_unknown_prices_short_lifetimes_and_usage_never_schedule() {
        let mut lane = ready(Mode::Off);
        for active in [true, false] {
            assert_eq!(lane.tick(at(DELAY_MS), seen(active)), None);
            inactive(&lane, "disabled");
        }
        assert!(!lane.armed());
        let mut no_read = snapshot();
        no_read.cost.cache_read_usd_per_million = None;
        let mut no_write = snapshot();
        no_write.explicit_writes = true;
        let mut short = snapshot();
        short.ttl_s = 10;
        for (snapshot, tokens, reason) in [
            (no_read, Some(TOKENS), "cache prices unknown"),
            (no_write, Some(TOKENS), "cache prices unknown"),
            (short, Some(TOKENS), "cache lifetime too short"),
            (snapshot(), None, "prompt usage unknown"),
            (snapshot(), Some(0), "prompt usage unknown"),
            (snapshot(), Some(100), "uneconomic"),
        ] {
            let mut lane = Lane::new(Mode::Idle);
            request(&mut lane, snapshot, 0);
            lane.real_usage(tokens);
            for active in [true, false] {
                assert_eq!(lane.tick(at(0), seen(active)), None);
                inactive(&lane, reason);
            }
        }
    }

    #[test]
    fn refreshes_never_extend_the_real_request_horizon() {
        for (active, horizon) in [(true, ACTIVE_LIMIT_MS), (false, IDLE_LIMIT_MS)] {
            let mut lane = ready(Mode::Idle);
            let mut now = 0;
            for delta in [horizon / 3, horizon / 3, horizon / 3 - 1] {
                now += delta;
                let generation = lane.generation;
                lane.running = Some(Running {
                    generation,
                    started: now,
                });
                lane.finished(true);
                lane.tick(at(now), seen(active));
                scheduled(&lane);
                assert_eq!(lane.real_at, 0);
                assert_eq!(lane.status().next_at_ms, Some(WALL + now + DELAY_MS));
            }
            lane.tick(at(now + 1), seen(active));
            inactive(&lane, "real-request safety horizon reached");
            request(&mut lane, snapshot(), now + 1);
            lane.real_usage(Some(TOKENS));
            lane.tick(at(now + 1), seen(active));
            scheduled(&lane);
        }
    }

    #[test]
    fn total_refresh_spend_over_the_horizon_stays_within_the_avoided_miss() {
        // Cheap reads with a short lifetime: each refresh alone pays, but
        // the horizon fits more of them than the miss is worth.
        for (mode, active, horizon) in [
            (Mode::Streaming, true, ACTIVE_LIMIT_MS),
            (Mode::Idle, false, IDLE_LIMIT_MS),
        ] {
            let mut cheap = snapshot();
            cheap.ttl_s = 60;
            cheap.cost.cache_read_usd_per_million = Some(0.5);
            let mut lane = Lane::new(mode);
            request(&mut lane, cheap, 0);
            lane.real_usage(Some(TOKENS));
            let (mut spent, mut launches, mut decision) = (0.0, 0, None);
            for now in (0..=ACTIVE_LIMIT_MS).step_by(1000) {
                if lane.tick(at(now), seen(active)).is_some() {
                    let made = lane.status().decision.clone().unwrap();
                    spent += made.warm_cost;
                    launches += 1;
                    decision = Some(made);
                    lane.finished(true);
                }
            }
            let decision = decision.unwrap();
            let miss = decision.continuation_probability * decision.miss_cost;
            assert!(launches > 1, "{mode:?}");
            assert!(spent <= miss, "{mode:?}: {spent} > {miss}");
            assert!(spent + decision.warm_cost > miss - MIN_EXPECTED_SAVINGS);
            assert!(launches < horizon / 50_000, "{mode:?}: {launches}");
            inactive(&lane, "refresh budget spent");
            assert!(!lane.armed());
        }
    }

    #[test]
    fn the_wall_due_time_is_fixed_when_scheduled_whatever_either_clock_does() {
        let mut lane = ready(Mode::Streaming);
        lane.tick(at(10), seen(true));
        let status = lane.status().clone();
        for now in [11, 500, 1_000, DELAY_MS - 1] {
            lane.tick(at(now), seen(true));
            assert_eq!(lane.status(), &status, "{now}");
        }
        // The wall clock is read only with the real request: a later or
        // stepped wall time cannot move the due time it shows.
        assert_eq!(status.next_at_ms, Some(WALL + DELAY_MS));
    }

    #[test]
    fn an_external_log_boundary_invalidates_and_a_local_one_does_not() {
        let ended = |active, end| Tick {
            log_end: Some(end),
            ..seen(active)
        };
        for changed in [0, SOURCE - 1, SOURCE + 1] {
            let mut lane = ready(Mode::Idle);
            lane.tick(at(DELAY_MS), ended(false, changed));
            inactive(&lane, "session changed");
            assert_eq!(lane.tick(at(DELAY_MS), ended(false, SOURCE)), None);
            assert!(!lane.armed());
        }
        let mut lane = ready(Mode::Idle);
        lane.boundary(SOURCE + 64);
        lane.tick(at(0), ended(false, SOURCE + 64));
        scheduled(&lane);
        // The active writer's boundary may lead the owner's disk cursor.
        lane.tick(at(0), ended(true, SOURCE));
        scheduled(&lane);
    }

    #[test]
    fn a_failed_refresh_blocks_until_a_new_real_request_and_stale_ones_change_nothing() {
        let mut lane = ready(Mode::Streaming);
        assert!(lane.tick(at(DELAY_MS), seen(true)).is_some());
        lane.finished(false);
        for now in [DELAY_MS, 2 * DELAY_MS] {
            assert_eq!(lane.tick(at(now), seen(true)), None);
            inactive(&lane, "refresh failed; waiting for real request");
        }
        request(&mut lane, snapshot(), 0);
        lane.real_usage(Some(TOKENS));
        assert!(lane.tick(at(DELAY_MS), seen(true)).is_some());
        // A real request preempts the refresh: cancelled, its end is stale.
        request(&mut lane, snapshot(), DELAY_MS);
        assert!(lane.take_cancel());
        assert!(!lane.take_cancel(), "asked once");
        lane.real_usage(Some(TOKENS));
        lane.finished(false);
        assert!(!lane.blocked);
        lane.tick(at(DELAY_MS), seen(true));
        scheduled(&lane);
        assert!(lane.tick(at(DELAY_MS), seen(true)).is_none());
        lane.failed();
        assert!(lane.armed(), "no refresh ran");
    }

    #[test]
    fn running_pending_and_handoff_hold_a_due_refresh() {
        let mut lane = ready(Mode::Idle);
        let pending = Tick {
            pending: true,
            ..seen(true)
        };
        assert_eq!(lane.tick(at(DELAY_MS), pending), None);
        inactive(&lane, "persisting refresh usage");
        assert!(lane.tick(at(DELAY_MS), seen(true)).is_some());
        assert_eq!(lane.tick(at(DELAY_MS), seen(true)), None);
        assert_eq!(lane.status().state, State::Refreshing);
        assert!(lane.next_tick(at(DELAY_MS)).is_some());
        lane.finish();
        assert!(lane.take_cancel());
        lane.finished(true);
        assert_eq!(lane.tick(at(2 * DELAY_MS), seen(true)), None);
        inactive(&lane, "writer handoff");
        lane.set_active(false);
        lane.tick(at(DELAY_MS), seen(true));
        scheduled(&lane);
        for (stopping, cancelled, attached, reason) in [
            (true, false, true, "stopped"),
            (false, true, true, "cancelled"),
            (false, false, false, "no attached views"),
        ] {
            let active = attached;
            let tick = Tick {
                active,
                attached,
                stopping,
                cancelled,
                ..Tick::default()
            };
            lane.tick(at(0), tick);
            inactive(&lane, reason);
        }
        lane.unavailable();
        inactive(&lane, "refresh worker unavailable");
    }

    #[test]
    fn economics_include_cached_reads_one_output_token_and_phase_probability() {
        for (phase, probability) in [(Phase::Streaming, 1.0), (Phase::Idle, 0.15)] {
            let decision = evaluate(100_000, Some(prices()), phase, true);
            assert_eq!(decision.phase, phase);
            assert!(decision.economics_available);
            close(decision.warm_cost, 0.02002);
            close(decision.miss_cost, 0.78);
            close(decision.continuation_probability, probability);
            close(decision.expected_savings, probability * 0.78 - 0.02002);
            assert_eq!(decision.action, Action::Warm);
        }
        // The idle probability can stop a streaming winner.
        let implicit = cost(Some(0.2), None);
        assert_eq!(eval(100_000, implicit, false).action, Action::Warm);
        let idle = evaluate(100_000, Some(implicit), Phase::Idle, false);
        assert_eq!(idle.action, Action::Stop);
        close(idle.expected_savings, 0.15 * 0.38 - 0.02002);
    }

    #[test]
    fn minimum_margin_is_inclusive_and_net_of_the_refresh() {
        let mut cost = cost(Some(0.0), None);
        cost.output_usd_per_million = 0.0;
        for (input, action) in [
            (MIN_EXPECTED_SAVINGS - 0.000001, Action::Stop),
            (MIN_EXPECTED_SAVINGS, Action::Warm),
            (MIN_EXPECTED_SAVINGS + 0.000001, Action::Warm),
        ] {
            cost.input_usd_per_million = input;
            let decision = eval(1_000_000, cost, false);
            assert!(decision.economics_available);
            close(decision.expected_savings, input);
            assert_eq!(decision.action, action);
        }
        cost.input_usd_per_million = MIN_EXPECTED_SAVINGS;
        cost.output_usd_per_million = 1.0;
        assert_eq!(eval(1_000_000, cost, false).action, Action::Stop);
    }

    #[test]
    fn implicit_caches_use_positive_writes_or_base_input_but_explicit_never_guesses() {
        close(eval(100_000, prices(), false).miss_cost, 0.78);
        for write in [None, Some(0.0)] {
            let implicit = eval(100_000, cost(Some(0.2), write), false);
            assert!(implicit.economics_available);
            close(implicit.miss_cost, 0.38);
        }
        // A known zero explicit write remains zero, not the base input rate.
        let explicit = eval(100_000, cost(Some(0.2), Some(0.0)), true);
        assert!(explicit.economics_available);
        assert_eq!(explicit.miss_cost, 0.0);
        assert_eq!(explicit.action, Action::Stop);
        unavailable(eval(100_000, cost(Some(0.2), None), true));
    }

    #[test]
    fn no_tokens_no_price_missing_reads_and_all_zero_rates_are_unavailable() {
        unavailable(eval(0, prices(), false));
        unavailable(evaluate(100_000, None, Phase::Idle, false));
        unavailable(eval(100_000, cost(None, Some(8.0)), false));
        for write in [None, Some(0.0)] {
            let mut cost = cost(Some(0.0), write);
            cost.input_usd_per_million = 0.0;
            cost.output_usd_per_million = 0.0;
            for explicit in [false, true] {
                unavailable(eval(100_000, cost, explicit));
            }
        }
    }

    #[test]
    fn invalid_prices_never_produce_nan_or_warm() {
        for bad in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -1.0,
            1_000_001.0,
        ] {
            for field in 0..4 {
                let mut cost = prices();
                match field {
                    0 => cost.input_usd_per_million = bad,
                    1 => cost.output_usd_per_million = bad,
                    2 => cost.cache_read_usd_per_million = Some(bad),
                    _ => cost.cache_write_usd_per_million = Some(bad),
                }
                unavailable(eval(u64::MAX, cost, false));
            }
        }
    }

    #[test]
    fn cheap_reads_stay_finite_and_dear_ones_have_no_negative_miss_or_positive_savings() {
        let free = eval(u64::MAX, cost(Some(0.0), Some(8.0)), true);
        assert!(free.economics_available);
        assert!(free.warm_cost.is_finite());
        assert!(free.miss_cost.is_finite());
        assert!(free.expected_savings.is_finite());
        assert_eq!(free.action, Action::Warm);
        let dear = eval(100_000, cost(Some(10.0), Some(8.0)), true);
        assert!(dear.economics_available);
        assert_eq!(dear.miss_cost, 0.0);
        assert!(dear.expected_savings < 0.0);
        assert_eq!(dear.action, Action::Stop);
    }

    #[test]
    fn long_context_selects_all_rates_at_the_strict_boundary_without_fallback() {
        let mut cost = prices();
        // Malformed tiers are unavailable.
        cost.above = above(0, 8.0, Some(0.4), Some(16.0));
        unavailable(eval(100_000, cost, true));
        cost.above = above(10, 8.0, Some(f64::NAN), Some(16.0));
        unavailable(eval(100_000, cost, true));
        cost.above = above(100_000, 10.0, Some(0.5), Some(20.0));
        let base = eval(100_000, cost, true);
        close(base.warm_cost, 0.02002);
        close(base.miss_cost, 0.78);
        let high = eval(100_001, cost, true);
        close(high.warm_cost, 0.0500405);
        close(high.miss_cost, 1.9500195);
        cost.above = above(100_000, 10.0, Some(0.5), None);
        unavailable(eval(100_001, cost, true));
        close(eval(100_001, cost, false).miss_cost, 0.9500095);
        cost.above = above(100_000, 10.0, None, None);
        unavailable(eval(100_001, cost, false));
        assert!(eval(100_000, cost, true).economics_available);
    }

    #[test]
    fn refresh_delay_leaves_the_required_margin_without_overflow() {
        for ttl in [0, 1, 9, 10] {
            assert_eq!(delay_ms(ttl), None);
        }
        for (ttl, delay) in [
            (11, 1000),
            (15, 5000),
            (99, 89_000),
            (100, 90_000),
            (101, 90_900),
            (300, 270_000),
            (3600, 3_240_000),
            (86400, 77_760_000),
        ] {
            assert_eq!(delay_ms(ttl), Some(delay));
        }
        let ttl_ms = u64::from(u32::MAX) * 1000;
        assert_eq!(delay_ms(u32::MAX), Some(ttl_ms * 9 / 10));
    }

    fn status(state: State, reason: Option<&str>, next: Option<u64>, decision: Decision) -> Status {
        let (reason, next_at_ms) = (reason.map(Into::into), next);
        let decision = Some(decision);
        Status {
            state,
            reason,
            next_at_ms,
            decision,
        }
    }

    #[test]
    fn status_text_owns_due_seconds_economics_and_a_single_line_reason() {
        let idle = evaluate(100_000, Some(prices()), Phase::Idle, true);
        let reason = Some("cache ready\n next\trefresh");
        let mut status = status(State::Scheduled, reason, Some(2001), idle);
        let text = status.text(1000);
        for part in [
            "cache warming: scheduled",
            "due in 2s",
            "idle · warm · p=0.15",
            "expected savings=$0.10",
            "miss=$0.78",
            "min margin=$0.05",
            "cache ready next refresh",
            &format!("refresh={}", dollars(0.02002)),
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert_eq!(text.lines().count(), 1);
        for (now, due) in [(2000, 1), (2001, 0), (u64::MAX, 0)] {
            assert!(status.text(now).contains(&format!("due in {due}s")));
        }
        status.next_at_ms = Some(u64::MAX);
        assert!(status.text(0).contains("due in 18446744073709552s"));
        status.state = State::Refreshing;
        status.next_at_ms = None;
        assert!(status.text(0).starts_with("cache warming: refreshing"));
        assert!(!status.text(0).contains("due in"));
    }

    #[test]
    fn unavailable_and_negative_status_economics_are_not_shown_as_free_savings() {
        let unknown = evaluate(100_000, None, Phase::Streaming, false);
        let mut status = status(State::Inactive, None, None, unknown);
        let text = status.text(0);
        for part in [
            "streaming · stop · p=1.00",
            "economics unavailable",
            "expected savings=unknown",
            "refresh=unknown · miss=unknown",
            "min margin=$0.05",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        status.decision = Some(eval(100_000, cost(Some(10.0), Some(8.0)), true));
        assert!(status.text(0).contains("expected savings=-$"));
    }

    #[test]
    fn status_round_trips_as_public_data_with_native_enum_names() {
        let idle = evaluate(100_000, Some(prices()), Phase::Idle, true);
        for status in [
            status(State::Refreshing, Some("refresh due"), Some(10_000), idle),
            Status::default(),
        ] {
            let value = serde_json::to_value(&status).unwrap();
            if status.decision.is_some() {
                assert_eq!(value["state"], "refreshing");
                assert_eq!(value["decision"]["phase"], "idle");
                assert_eq!(value["decision"]["action"], "warm");
            }
            assert_eq!(serde_json::from_value::<Status>(value).unwrap(), status);
        }
    }
}
