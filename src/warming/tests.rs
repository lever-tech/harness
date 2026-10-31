use super::*;
use crate::{
    record::{Attempt, Record},
    test_support::{config, tempdir, write},
};
use serde_json::json;
use std::{sync::mpsc::SyncSender, time::Duration};

const SOURCE: u64 = 128;
const TOKENS: u64 = 100_000;
const DELAY_MS: u64 = 3_240_000;

fn fixture() -> Config {
    let dir = tempdir();
    let path = dir.path().join("config.yaml");
    write(
        &path,
        config(json!({
            "default": "fixture",
            "endpoint": "http://127.0.0.1:1/v1/chat/completions",
            "model": "fixture",
            "proxy_env": false,
            "prompt_cache": {"short": 3600, "long": 3600},
            "cost": {
                "input_usd_per_million": 20.0,
                "cache_read_usd_per_million": 0.1,
                "output_usd_per_million": 20.0,
            },
        })),
    );
    Config::load(&path, None).unwrap()
}

fn prepared(cfg: &Config, source: u64) -> Prepared {
    request::prepare(
        cfg,
        &crate::turn::frame(cfg, &[]),
        br#"{"model":"fixture","stream":true,"messages":[]}"#,
        Vec::new(),
        source,
    )
    .unwrap()
}

fn usage(tokens: u64) -> Usage {
    Usage::parse(&json!({"prompt_tokens": tokens, "completion_tokens": 1})).unwrap()
}

fn configured(cfg: &Config) -> (Arc<Lane>, Clock) {
    let clock = Clock::test(None);
    let lane = Lane::new(clock.clone());
    lane.configure(cfg).unwrap();
    // Evaluate the real scheduler, but never allow a due tick (even a buggy
    // one) to send traffic. Eligibility and diagnostics precede client lookup.
    lock(&lane.inner).client = None;
    lane.capacity(true);
    (lane, clock)
}

fn ready(mode: Mode) -> (Arc<Lane>, Clock) {
    let mut cfg = fixture();
    cfg.file.cache_warming = mode;
    let (lane, clock) = configured(&cfg);
    lane.real_request(prepared(&cfg, SOURCE));
    lane.real_usage(Some(usage(TOKENS)));
    (lane, clock)
}

fn tick(lane: &Lane, active: bool) {
    let end = lock(&lane.inner).expected_end;
    lane.tick(active, true, false, false, end);
}

fn inactive(lane: &Lane, reason: &str) {
    let status = lane.status();
    assert_eq!(status.state, State::Inactive);
    assert_eq!(status.reason.as_deref(), Some(reason));
    assert_eq!(status.next_at_ms, None);
}

fn metered(clock: &Clock, source: u64, error: Option<&str>) -> Warm {
    Warm {
        at_ms: clock.wall_ms(),
        phase: Phase::Streaming,
        source,
        exchange: Attempt {
            attempt: 1,
            http_status: 200,
            error: error.map(str::to_owned),
            usage: Some(
                Usage::parse(&json!({
                    "prompt_tokens": TOKENS,
                    "completion_tokens": 1,
                    "prompt_tokens_details": {"cached_tokens": TOKENS},
                    "cost": 0.125,
                }))
                .unwrap(),
            ),
            cost_usd_estimate: Some(0.5),
            body_sha256: "0123456789abcdef".into(),
            ..Attempt::default()
        },
    }
}

fn refresh(lane: &Lane, clock: &Clock, succeeded: bool) -> Warm {
    let mut inner = lock(&lane.inner);
    let generation = inner.generation;
    let source = inner.snapshot.as_ref().unwrap().request.source;
    let record = metered(clock, source, (!succeeded).then_some("IncompleteResponse"));
    complete(
        &mut inner,
        generation,
        record.clone(),
        succeeded,
        clock.moment().millis(),
    );
    record
}

// The worker cannot finish before release. finish_active joins it, so no
// is_finished polling or scheduling-dependent completion notification is needed.
fn fake_job(lane: &Lane, record: Warm, succeeded: bool) -> (Arc<Flag>, SyncSender<()>) {
    let flag = Arc::new(Flag::new(false));
    let (release, wait) = mpsc::sync_channel(1);
    let (send, result) = mpsc::sync_channel(1);
    let fallback = record.clone();
    let handle = std::thread::spawn(move || {
        if wait.recv().is_ok() {
            let _ = send.send((record, succeeded));
        }
    });
    let mut inner = lock(&lane.inner);
    assert!(inner.job.is_none());
    inner.job = Some(Job {
        flag: flag.clone(),
        handle,
        result,
        generation: inner.generation,
        started_ms: lane.clock.moment().millis(),
        fallback,
    });
    (flag, release)
}

#[test]
fn default_active_policy_schedules_only_after_real_usage() {
    let cfg = fixture();
    assert_eq!(cfg.file.cache_warming, Mode::Streaming);
    let request = prepared(&cfg, SOURCE);
    assert_eq!(request.ttl_s, Some(3600));
    assert!(request.cost.is_some());
    assert!(!request.explicit_writes);
    assert_eq!(request.prompt_tokens, None);
    let (lane, clock) = configured(&cfg);
    assert_eq!(lock(&lane.inner).mode, Mode::Streaming);
    lane.real_request(request);
    tick(&lane, true);
    inactive(&lane, "real request in progress");
    lane.real_usage(Some(usage(TOKENS)));
    tick(&lane, true);
    let status = lane.status();
    assert_eq!(status.state, State::Scheduled);
    assert_eq!(status.next_at_ms, Some(clock.wall_ms() + DELAY_MS));
    let decision = status.decision.unwrap();
    assert_eq!(decision.phase, Phase::Streaming);
    assert_eq!(decision.continuation_probability, 1.0);
    assert_eq!(decision.action, Action::Warm);
    assert!(decision.expected_savings >= warming::MIN_EXPECTED_SAVINGS);
    clock.advance(Duration::from_millis(DELAY_MS - 1));
    tick(&lane, true);
    assert_eq!(lane.status().state, State::Scheduled);
    assert!(lock(&lane.inner).job.is_none());
    assert!(!lane.retained());
}

#[test]
fn idle_is_opt_in_and_includes_active_warming() {
    for mode in [Mode::Streaming, Mode::Idle] {
        let (lane, clock) = ready(mode);
        tick(&lane, false);
        if mode == Mode::Streaming {
            inactive(&lane, "idle warming disabled");
        } else {
            let status = lane.status();
            assert_eq!(status.state, State::Scheduled);
            assert_eq!(status.next_at_ms, Some(clock.wall_ms() + DELAY_MS));
            let decision = status.decision.unwrap();
            assert_eq!(decision.phase, Phase::Idle);
            assert_eq!(decision.continuation_probability, 0.15);
            assert_eq!(decision.action, Action::Warm);
        }
        tick(&lane, true);
        assert_eq!(lane.status().state, State::Scheduled);
        assert_eq!(lane.status().decision.unwrap().phase, Phase::Streaming);
        assert!(!lane.retained());
    }
}

#[test]
fn disabled_policy_never_schedules_in_either_phase() {
    let (lane, clock) = ready(Mode::Off);
    for active in [true, false] {
        tick(&lane, active);
        inactive(&lane, "disabled");
        clock.advance(Duration::from_millis(DELAY_MS));
        tick(&lane, active);
        inactive(&lane, "disabled");
        assert!(lock(&lane.inner).job.is_none());
    }
    assert!(!lane.retained());
}

#[test]
fn unknown_lifetime_prices_and_usage_never_schedule() {
    let mut cfg = fixture();
    cfg.file.cache_warming = Mode::Idle;
    let base = prepared(&cfg, SOURCE);
    let mut no_ttl = base.clone();
    no_ttl.ttl_s = None;
    let mut no_cost = base.clone();
    no_cost.cost = None;
    let mut no_read = base.clone();
    no_read.cost.as_mut().unwrap().cache_read_usd_per_million = None;
    let mut no_write = base.clone();
    no_write.explicit_writes = true;
    let mut short_ttl = base.clone();
    short_ttl.ttl_s = Some(10);
    for (request, reported, reason) in [
        (no_ttl, Some(usage(TOKENS)), "cache lifetime unknown"),
        (no_cost, Some(usage(TOKENS)), "cache prices unknown"),
        (no_read, Some(usage(TOKENS)), "cache prices unknown"),
        (no_write, Some(usage(TOKENS)), "cache prices unknown"),
        (short_ttl, Some(usage(TOKENS)), "cache lifetime too short"),
        (base.clone(), None, "prompt usage unknown"),
        (base.clone(), Some(usage(0)), "prompt usage unknown"),
        (base, Some(usage(100)), "uneconomic"),
    ] {
        let (lane, _) = configured(&cfg);
        lane.real_request(request);
        lane.real_usage(reported);
        for active in [true, false] {
            tick(&lane, active);
            inactive(&lane, reason);
            assert!(lock(&lane.inner).job.is_none());
        }
        assert!(!lane.retained());
    }
}

#[test]
fn real_busy_suppresses_even_an_overdue_refresh() {
    let cfg = fixture();
    let (lane, clock) = configured(&cfg);
    lane.real_request(prepared(&cfg, SOURCE));
    clock.advance(Duration::from_millis(DELAY_MS));
    tick(&lane, true);
    inactive(&lane, "real request in progress");
    assert!(lock(&lane.inner).real_busy);
    assert!(lock(&lane.inner).job.is_none());
    lane.real_usage(Some(usage(TOKENS)));
    tick(&lane, true);
    assert_eq!(lane.status().state, State::Scheduled);
    assert_eq!(lane.status().next_at_ms, Some(clock.wall_ms()));
}

#[test]
fn successful_refreshes_never_extend_the_real_request_horizon() {
    for (active, horizon) in [
        (true, warming::ACTIVE_LIMIT_MS),
        (false, warming::IDLE_LIMIT_MS),
    ] {
        let (lane, clock) = ready(Mode::Idle);
        let real_at = clock.moment().millis();
        // Simulate completions directly: no due refresh is executed.
        for delta in [horizon / 3, horizon / 3, horizon / 3 - 1] {
            clock.advance(Duration::from_millis(delta));
            let record = refresh(&lane, &clock, true);
            assert_eq!(lane.take_records(), vec![record]);
            lane.records_persisted();
            tick(&lane, active);
            assert_eq!(lane.status().state, State::Scheduled);
            assert_eq!(lock(&lane.inner).real_at_ms, real_at);
            assert_eq!(lock(&lane.inner).refreshed_at_ms, clock.moment().millis());
            assert_eq!(lane.status().next_at_ms, Some(clock.wall_ms() + DELAY_MS));
        }
        clock.advance(Duration::from_millis(1));
        tick(&lane, active);
        inactive(&lane, "real-request safety horizon reached");
        assert_eq!(lock(&lane.inner).real_at_ms, real_at);
        assert!(!lane.retained());
        // Only another real request opens a fresh horizon.
        let cfg = fixture();
        lane.real_request(prepared(&cfg, SOURCE));
        lane.real_usage(Some(usage(TOKENS)));
        tick(&lane, active);
        assert_eq!(lane.status().state, State::Scheduled);
        assert_eq!(lock(&lane.inner).real_at_ms, clock.moment().millis());
    }
}

#[test]
fn an_external_log_boundary_invalidates_the_snapshot() {
    for changed in [None, Some(SOURCE - 1), Some(SOURCE + 1)] {
        let (lane, _) = ready(Mode::Idle);
        lane.tick(false, true, false, false, changed);
        inactive(&lane, "session changed");
        assert!(lock(&lane.inner).snapshot.is_none());
        assert_eq!(lock(&lane.inner).next_at_ms, None);
        // Seeing the old boundary again cannot resurrect replay material.
        lane.tick(false, true, false, false, Some(SOURCE));
        assert!(lock(&lane.inner).snapshot.is_none());
        assert!(!lane.retained());
    }
}

#[test]
fn a_known_local_boundary_preserves_snapshot_provenance() {
    let (lane, clock) = ready(Mode::Idle);
    let generation = lock(&lane.inner).generation;
    lane.boundary(SOURCE + 64);
    lane.tick(false, true, false, false, Some(SOURCE + 64));
    assert_eq!(lane.status().state, State::Scheduled);
    assert_eq!(lane.status().next_at_ms, Some(clock.wall_ms() + DELAY_MS));
    let inner = lock(&lane.inner);
    let snapshot = inner.snapshot.as_ref().unwrap();
    assert_eq!(inner.generation, generation);
    assert_eq!(snapshot.generation, generation);
    assert_eq!(snapshot.request.source, SOURCE);
    assert_eq!(inner.expected_end, Some(SOURCE + 64));
}

#[test]
fn a_failed_refresh_blocks_retries_until_a_new_real_request() {
    let (lane, clock) = ready(Mode::Streaming);
    let record = refresh(&lane, &clock, false);
    assert!(record.valid());
    assert_eq!(lane.take_records(), vec![record]);
    lane.records_persisted();
    for delta in [0, DELAY_MS] {
        clock.advance(Duration::from_millis(delta));
        tick(&lane, true);
        inactive(&lane, "refresh failed; waiting for real request");
        assert!(lock(&lane.inner).blocked);
        assert!(lock(&lane.inner).job.is_none());
    }
    let cfg = fixture();
    lane.real_request(prepared(&cfg, SOURCE + 64));
    lane.real_usage(Some(usage(TOKENS)));
    tick(&lane, true);
    assert!(!lock(&lane.inner).blocked);
    assert_eq!(lane.status().state, State::Scheduled);
}

#[test]
fn a_persistence_lease_blocks_new_jobs_until_acknowledged() {
    let (lane, clock) = ready(Mode::Streaming);
    let record = refresh(&lane, &clock, true);
    clock.advance(Duration::from_millis(DELAY_MS));
    tick(&lane, true);
    inactive(&lane, "persisting refresh usage");
    assert!(lane.retained());
    let records = lane.take_records();
    assert_eq!(records, vec![record.clone()]);
    assert!(lock(&lane.inner).pending.is_empty());
    assert!(lock(&lane.inner).persisting);
    assert!(lane.take_records().is_empty());
    tick(&lane, true);
    inactive(&lane, "persisting refresh usage");
    assert!(lock(&lane.inner).job.is_none());
    assert!(lane.retained());
    // A failed append restores the same bill, not permission to run again.
    lane.restore_records(records);
    assert!(!lock(&lane.inner).persisting);
    tick(&lane, true);
    inactive(&lane, "persisting refresh usage");
    assert_eq!(lane.take_records(), vec![record]);
    lane.boundary(SOURCE + 64);
    lane.records_persisted();
    tick(&lane, true);
    assert_eq!(lane.status().state, State::Scheduled);
    assert!(!lane.retained());
    assert!(lane.take_records().is_empty());
}

#[test]
fn restoring_a_failed_append_keeps_older_bills_before_newer_ones() {
    let (lane, clock) = ready(Mode::Streaming);
    let first = refresh(&lane, &clock, true);
    let leased = lane.take_records();
    clock.advance(Duration::from_millis(1));
    let second = refresh(&lane, &clock, false);
    lane.restore_records(leased);
    assert_eq!(lane.take_records(), vec![first, second]);
    assert!(lane.take_records().is_empty());
    lane.records_persisted();
    assert!(!lane.retained());
}

#[test]
fn real_request_preemption_keeps_stale_billing_without_changing_new_state() {
    for succeeded in [false, true] {
        let (lane, clock) = ready(Mode::Streaming);
        let old_generation = lock(&lane.inner).generation;
        let record = metered(&clock, SOURCE, (!succeeded).then_some("Cancelled"));
        let (flag, release) = fake_job(&lane, record.clone(), succeeded);
        clock.advance(Duration::from_millis(1));
        let cfg = fixture();
        lane.real_request(prepared(&cfg, SOURCE + 64));
        assert!(flag.load(Ordering::Acquire));
        assert_ne!(lock(&lane.inner).generation, old_generation);
        tick(&lane, true);
        inactive(&lane, "real request in progress");
        lane.real_usage(Some(usage(TOKENS)));
        let next = lock(&lane.inner).next_at_ms;
        let real_at = lock(&lane.inner).real_at_ms;
        release.send(()).unwrap();
        assert_eq!(lane.finish_active().unwrap(), vec![record]);
        {
            let inner = lock(&lane.inner);
            assert!(
                !inner.blocked,
                "a stale failure must not block its replacement"
            );
            assert_eq!(inner.real_at_ms, real_at);
            assert_eq!(inner.refreshed_at_ms, real_at);
            assert_eq!(inner.next_at_ms, next);
            assert_eq!(inner.snapshot.as_ref().unwrap().request.source, SOURCE + 64);
        }
        assert!(lane.take_records().is_empty());
        assert!(lane.finish_active().unwrap().is_empty());
        lane.records_persisted();
        lane.set_active(false);
        assert!(lock(&lane.inner).snapshot.is_none());
        lane.real_request(prepared(&cfg, SOURCE + 64));
        lane.real_usage(Some(usage(TOKENS)));
        tick(&lane, true);
        assert_eq!(lane.status().state, State::Scheduled);
        assert!(!lane.retained());
    }
}

#[test]
fn lifecycle_preemption_cancels_without_forgetting_in_flight_usage() {
    for cause in [
        "inactive",
        "invalidate",
        "stop",
        "stopping",
        "cancelled",
        "detached",
        "external",
    ] {
        let (lane, clock) = ready(Mode::Streaming);
        lane.set_active(true);
        let record = metered(&clock, SOURCE, Some("Cancelled"));
        let (flag, release) = fake_job(&lane, record.clone(), false);
        match cause {
            "inactive" => lane.set_active(false),
            "invalidate" => lane.invalidate("frame changed"),
            "stop" => lane.stop(),
            "stopping" => lane.tick(true, true, true, false, Some(SOURCE)),
            "cancelled" => lane.tick(true, true, false, true, Some(SOURCE)),
            "detached" => lane.tick(false, false, false, false, Some(SOURCE)),
            "external" => lane.tick(false, true, false, false, Some(SOURCE + 1)),
            _ => unreachable!(),
        }
        assert!(flag.load(Ordering::Acquire), "{cause}");
        assert!(lane.retained(), "{cause}");
        assert!(
            lane.take_records().is_empty(),
            "worker has not been released"
        );
        release.send(()).unwrap();
        assert_eq!(lane.finish_active().unwrap(), vec![record], "{cause}");
        assert!(lane.finish_active().unwrap().is_empty(), "{cause}");
        lane.records_persisted();
        assert!(!lane.retained(), "{cause}");
    }
}

#[test]
fn in_flight_refresh_timeout_uses_only_the_test_clock() {
    let (lane, clock) = ready(Mode::Streaming);
    let record = metered(&clock, SOURCE, Some("Cancelled"));
    let (flag, release) = fake_job(&lane, record.clone(), false);
    tick(&lane, true);
    assert_eq!(lane.status().state, State::Refreshing);
    clock.advance(Duration::from_millis(29_999));
    tick(&lane, true);
    assert!(!flag.load(Ordering::Acquire));
    clock.advance(Duration::from_millis(1));
    tick(&lane, true);
    assert!(flag.load(Ordering::Acquire));
    assert!(lane.retained());
    release.send(()).unwrap();
    assert_eq!(lane.finish_active().unwrap(), vec![record]);
    lane.records_persisted();
    assert!(!lane.retained());
}

#[test]
fn finalization_cancels_and_meters_once_without_entering_inference_state() {
    let (lane, clock) = ready(Mode::Streaming);
    lane.set_active(true);
    let record = metered(&clock, SOURCE, Some("Cancelled"));
    assert!(record.valid());
    let (flag, release) = fake_job(&lane, record.clone(), false);
    release.send(()).unwrap();
    let records = lane.finish_active().unwrap();
    assert!(flag.load(Ordering::Acquire));
    assert_eq!(records, vec![record]);
    assert!(!lock(&lane.inner).active);
    assert!(!lock(&lane.inner).real_busy);
    assert!(lock(&lane.inner).job.is_none());
    assert!(lane.retained(), "billing remains leased until persisted");
    let mut core = lh_core::Core::default();
    core.usage.add(Some(usage(123)), None);
    core.turn = core.usage.clone();
    let inference = core.usage.clone();
    let turn = core.turn.clone();
    let rows = core.body.len();
    for record in records {
        core.record_event(Record::Warm(record), clock.moment());
    }
    assert!(lane.take_records().is_empty());
    assert!(lane.finish_active().unwrap().is_empty());
    assert_eq!(core.warm_requests, 1);
    assert_eq!(core.warming_usage.prompt, TOKENS);
    assert_eq!(core.warming_usage.completion, 1);
    assert_eq!(core.warming_usage.cached, TOKENS);
    assert_eq!(core.warming_usage.cost_usd, 0.125);
    assert_eq!(core.usage, inference);
    assert_eq!(core.turn, turn);
    assert!(core.model_activity.is_none());
    assert!(core.activity.is_none());
    assert!(core.streamed_text.is_empty());
    assert_eq!(core.body.len(), rows);
    lane.records_persisted();
    assert!(!lane.retained());
}

#[test]
fn insufficient_billing_capacity_blocks_even_a_due_refresh() {
    let (lane, clock) = ready(Mode::Streaming);
    lane.capacity(false);
    clock.advance(Duration::from_millis(DELAY_MS));
    tick(&lane, true);
    inactive(&lane, "insufficient log capacity for billing");
    assert!(lock(&lane.inner).job.is_none());
    assert!(!lane.retained());
    lane.capacity(true);
    tick(&lane, true);
    assert_eq!(lane.status().state, State::Scheduled);
}

#[test]
fn active_writer_boundary_lag_does_not_look_like_an_external_edit() {
    let (lane, _) = ready(Mode::Streaming);
    lane.boundary(SOURCE + 64);
    // The owner may still be looking at an older disk cursor while the
    // active writer has already published its own append boundary.
    lane.tick(true, true, false, false, Some(SOURCE));
    assert_eq!(lane.status().state, State::Scheduled);
    assert_eq!(
        lock(&lane.inner).snapshot.as_ref().unwrap().request.source,
        SOURCE
    );
}

#[test]
fn writer_handoff_stays_closed_after_billing_until_the_turn_is_inactive() {
    let (lane, clock) = ready(Mode::Idle);
    let record = metered(&clock, SOURCE, None);
    let (flag, release) = fake_job(&lane, record.clone(), true);
    release.send(()).unwrap();
    assert_eq!(lane.finish_active().unwrap(), vec![record]);
    assert!(flag.load(Ordering::Acquire));
    lane.records_persisted();
    tick(&lane, true);
    inactive(&lane, "writer handoff");
    assert!(lock(&lane.inner).job.is_none());
    assert!(!lane.retained());
    lane.set_active(false);
    tick(&lane, false);
    assert_eq!(lane.status().state, State::Scheduled);
    assert_eq!(lane.status().decision.unwrap().phase, Phase::Idle);
}

#[test]
fn a_worker_without_a_result_cannot_be_retried_after_finalization() {
    let (lane, clock) = ready(Mode::Idle);
    let (send, result) = mpsc::sync_channel(1);
    let handle = std::thread::spawn(move || drop(send));
    {
        let mut inner = lock(&lane.inner);
        inner.job = Some(Job {
            flag: Arc::new(Flag::new(false)),
            handle,
            result,
            generation: inner.generation,
            started_ms: lane.clock.moment().millis(),
            fallback: metered(&clock, SOURCE, Some("WarmingWorkerFailed")),
        });
    }
    // Either reporting a worker error or returning no records is acceptable;
    // silently admitting another charged job against this snapshot is not.
    let records = lane.finish_active().unwrap();
    assert_eq!(records.len(), 1);
    lane.records_persisted();
    lane.set_active(false);
    tick(&lane, false);
    assert!(lock(&lane.inner).blocked);
    assert_eq!(lane.status().state, State::Inactive);
    assert_eq!(lane.status().next_at_ms, None);
    assert!(lock(&lane.inner).job.is_none());
}
