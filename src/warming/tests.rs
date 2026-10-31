//! The driver: replay material, jobs and billing. The policy's own tests
//! are `lh_engine::warming`'s.
use super::*;
use crate::record::{Attempt, Record};
use lh_core::usage::Usage;
use lh_core::warming::{Phase, State};
use lh_host::{config::Config, http::Client};
use lh_testkit::{Peer, config, tempdir, write};
use serde_json::json;
use std::{sync::mpsc::SyncSender, time::Duration};

const SOURCE: u64 = 128;
const TOKENS: u64 = 100_000;
const DELAY_MS: u64 = 3_240_000;

fn fixture(endpoint: &str) -> Config {
    let dir = tempdir();
    let path = dir.path().join("config.yaml");
    write(
        &path,
        config(json!({
            "default": "fixture",
            "endpoint": endpoint,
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
    let warm = br#"{"model":"fixture","stream":true,"messages":[],"max_tokens":1}"#;
    let frame = lh_host::config::frame(cfg, &[]);
    request::prepare(cfg, &frame, &Arc::from(&warm[..]), "s", source).unwrap()
}

/// A lane whose real request reported usage, sending to `endpoint`.
fn ready(mode: Mode, endpoint: &str, notify: Arc<dyn Fn() + Send + Sync>) -> (Arc<Lane>, Clock) {
    let cfg = fixture(endpoint);
    let clock = Clock::test(None);
    let lane = Lane::new(clock.clone(), notify);
    lane.configure(mode);
    lane.capacity(true);
    let client = Arc::new(Client::new(None, false, clock.clone()).unwrap());
    lane.real_request(
        prepared(&cfg, SOURCE),
        Connection::fixed(client, Some("synthetic-key")),
    );
    lane.real_usage(Some(TOKENS));
    (lane, clock)
}

/// Nothing listens there: a refresh that ever ran would fail to connect.
const NOWHERE: &str = "http://127.0.0.1:1/v1/chat/completions";

fn metered(clock: &Clock, error: Option<&str>) -> Warm {
    Warm {
        at_ms: clock.wall_ms(),
        phase: Phase::Streaming,
        source: SOURCE,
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

/// Launches the due refresh, then puts in its place a worker that cannot
/// finish before release. finish_active joins it, so no completion timing
/// is involved.
fn fake_job(
    lane: &Lane,
    clock: &Clock,
    result: Option<(Warm, bool)>,
) -> (Arc<Flag>, SyncSender<()>) {
    clock.advance(Duration::from_millis(DELAY_MS));
    lane.tick(true, true, false, false, Some(SOURCE));
    assert_eq!(lane.status().state, State::Refreshing);
    let flag = Arc::new(Flag::new(false));
    let (release, wait) = mpsc::sync_channel(1);
    let (send, receiver) = mpsc::sync_channel(1);
    let handle = std::thread::spawn(move || {
        if wait.recv().is_ok() {
            let _ = send.send(result);
        }
    });
    let mut inner = lock(&lane.inner);
    // The launched one goes nowhere: it is let go, never joined.
    inner.job = Some(Job {
        flag: flag.clone(),
        handle,
        result: receiver,
    });
    (flag, release)
}

#[test]
fn a_due_refresh_sends_the_snapshot_with_the_current_key_and_bills_once() {
    let stream = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":100000,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
    let peer = Peer::start(vec![lh_testkit::response(stream)]);
    let (done, finished) = mpsc::sync_channel(1);
    let notify = Arc::new(move || {
        let _ = done.try_send(());
    });
    let (lane, clock) = ready(Mode::Streaming, &peer.url, notify);
    clock.advance(Duration::from_millis(DELAY_MS - 1));
    lane.tick(true, true, false, false, Some(SOURCE));
    assert_eq!(lane.status().state, State::Scheduled);
    assert!(!lane.retained());
    clock.advance(Duration::from_millis(1));
    lane.tick(true, true, false, false, Some(SOURCE));
    assert!(lane.retained());
    // Told when it ends, the writer takes its billing: the join only
    // waits for the worker to exit.
    finished.recv().unwrap();
    let (records, warning) = lane.finish_active();
    assert_eq!(warning, None);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].exchange.http_status, 200);
    assert_eq!(records[0].source, SOURCE);
    let requests = peer.finish();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .head
            .contains("authorization: Bearer synthetic-key\r\n")
    );
    assert!(!lane.retained());
}

#[test]
fn a_refresh_that_never_connected_leaves_no_billing_and_blocks_replay() {
    let (lane, clock) = ready(Mode::Streaming, NOWHERE, Arc::new(|| {}));
    clock.advance(Duration::from_millis(DELAY_MS));
    lane.tick(true, true, false, false, Some(SOURCE));
    let (records, warning) = lane.finish_active();
    assert!(records.is_empty(), "{records:?}");
    assert_eq!(warning, None);
    lane.set_active(false);
    lane.tick(true, true, false, false, Some(SOURCE));
    assert_eq!(
        lane.status().reason.as_deref(),
        Some("refresh failed; waiting for real request")
    );
    assert!(lock(&lane.inner).request.is_none());
    assert!(
        lock(&lane.inner).connection.is_none(),
        "no key kept without a snapshot"
    );
}

#[test]
fn pending_billing_blocks_new_jobs_until_taken_and_keeps_its_order() {
    let (lane, clock) = ready(Mode::Streaming, NOWHERE, Arc::new(|| {}));
    let (first, second) = (metered(&clock, None), metered(&clock, Some("Cancelled")));
    lane.pend(vec![first.clone(), second.clone()]);
    clock.advance(Duration::from_millis(DELAY_MS));
    lane.tick(true, true, false, false, Some(SOURCE));
    assert_eq!(
        lane.status().reason.as_deref(),
        Some("persisting refresh usage")
    );
    assert!(!lane.retained(), "finished billing never holds the owner");
    assert_eq!(lane.take_records(), vec![first, second]);
    assert!(lane.take_records().is_empty());
}

#[test]
fn a_running_refresh_is_bounded_only_by_its_own_deadline() {
    let (lane, clock) = ready(Mode::Streaming, NOWHERE, Arc::new(|| {}));
    let record = metered(&clock, Some("RequestTimeout"));
    let (flag, release) = fake_job(&lane, &clock, Some((record.clone(), false)));
    clock.advance(Duration::from_secs(60));
    lane.tick(true, true, false, false, Some(SOURCE));
    assert!(
        !flag.load(Ordering::Acquire),
        "the lane never cancels for time"
    );
    assert_eq!(lane.status().state, State::Refreshing);
    release.send(()).unwrap();
    assert_eq!(lane.finish_active(), (vec![record], None));
}

#[test]
fn real_request_preemption_keeps_stale_billing_without_changing_new_state() {
    for succeeded in [false, true] {
        let (lane, clock) = ready(Mode::Streaming, NOWHERE, Arc::new(|| {}));
        let record = metered(&clock, (!succeeded).then_some("Cancelled"));
        let (flag, release) = fake_job(&lane, &clock, Some((record.clone(), succeeded)));
        let cfg = fixture(NOWHERE);
        let client = Arc::new(Client::new(None, false, clock.clone()).unwrap());
        lane.real_request(prepared(&cfg, SOURCE + 64), Connection::fixed(client, None));
        assert!(flag.load(Ordering::Acquire));
        lane.real_usage(Some(TOKENS));
        release.send(()).unwrap();
        assert_eq!(lane.finish_active(), (vec![record], None));
        lane.set_active(false);
        lane.tick(true, true, false, false, Some(SOURCE + 64));
        assert_eq!(
            lane.status().state,
            State::Inactive,
            "streaming ends with the turn"
        );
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
        let (lane, clock) = ready(Mode::Idle, NOWHERE, Arc::new(|| {}));
        lane.set_active(true);
        let record = metered(&clock, Some("Cancelled"));
        let (flag, release) = fake_job(&lane, &clock, Some((record.clone(), false)));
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
        assert!(lane.take_records().is_empty(), "not released yet");
        release.send(()).unwrap();
        assert_eq!(lane.finish_active(), (vec![record], None), "{cause}");
        assert_eq!(lane.finish_active(), (vec![], None), "{cause}");
        assert!(!lane.retained(), "{cause}");
    }
}

#[test]
fn finalization_meters_once_without_entering_inference_state() {
    let (lane, clock) = ready(Mode::Streaming, NOWHERE, Arc::new(|| {}));
    let record = metered(&clock, Some("Cancelled"));
    assert!(record.valid());
    let (flag, release) = fake_job(&lane, &clock, Some((record.clone(), false)));
    release.send(()).unwrap();
    let (records, _) = lane.finish_active();
    assert!(flag.load(Ordering::Acquire));
    assert_eq!(records, vec![record]);
    let mut core = lh_front::Core::default();
    core.usage.add(
        Some(Usage::parse(&json!({"prompt_tokens":123,"completion_tokens":1})).unwrap()),
        None,
    );
    core.turn = core.usage.clone();
    let (inference, turn, rows) = (core.usage.clone(), core.turn.clone(), core.body.len());
    for record in records {
        core.record_event(Record::Warm(record), clock.moment());
    }
    assert_eq!(core.warm_requests, 1);
    assert_eq!(core.warming_usage.prompt, TOKENS);
    assert_eq!(core.warming_usage.cached, TOKENS);
    assert_eq!(core.warming_usage.cost_usd, 0.125);
    assert_eq!(core.usage, inference);
    assert_eq!(core.turn, turn);
    assert!(core.model_activity.is_none());
    assert!(core.streamed_text.is_empty());
    assert_eq!(core.body.len(), rows);
}

#[test]
fn writer_handoff_stays_closed_after_billing_until_the_turn_is_inactive() {
    let (lane, clock) = ready(Mode::Idle, NOWHERE, Arc::new(|| {}));
    let record = metered(&clock, None);
    let (_flag, release) = fake_job(&lane, &clock, Some((record.clone(), true)));
    release.send(()).unwrap();
    assert_eq!(lane.finish_active(), (vec![record], None));
    lane.tick(true, true, false, false, Some(SOURCE));
    assert_eq!(lane.status().reason.as_deref(), Some("writer handoff"));
    lane.set_active(false);
    lane.tick(true, true, false, false, Some(SOURCE));
    assert_eq!(lane.status().state, State::Scheduled);
}

#[test]
fn a_failed_or_panicking_worker_warns_once_and_is_never_retried() {
    let (lane, clock) = ready(Mode::Streaming, NOWHERE, Arc::new(|| {}));
    let (_flag, release) = fake_job(&lane, &clock, None);
    lane.panicking();
    drop(release);
    let (records, warning) = lane.finish_active();
    assert!(records.is_empty());
    assert_eq!(
        warning.as_deref(),
        Some("cache warming failed: WarmingWorkerFailed")
    );
    lane.set_active(false);
    lane.tick(true, true, false, false, Some(SOURCE));
    assert_eq!(
        lane.status().reason.as_deref(),
        Some("refresh worker failed")
    );
    assert!(!lane.retained());
    // Another failure, after a new real request, is not said again.
    let cfg = fixture(NOWHERE);
    let client = Arc::new(Client::new(None, false, clock.clone()).unwrap());
    lane.real_request(prepared(&cfg, SOURCE), Connection::fixed(client, None));
    lane.real_usage(Some(TOKENS));
    let (_flag, release) = fake_job(&lane, &clock, None);
    drop(release);
    assert_eq!(lane.finish_active(), (vec![], None));
}
