use super::common::*;
use lh_core::status::Phase;
use lh_session::{
    machine::{Config, Effect, Input},
    record::Outcome,
    retry::{Budget, RECONNECT_JITTER_MS},
};

fn pending_attempt(session: &Session) -> Option<u32> {
    session.effects.iter().find_map(|effect| match effect {
        Effect::Request { request, .. } => Some(request.attempt),
        _ => None,
    })
}

#[test]
fn offline_pauses_retry_burn_and_surfaces_offline_status() {
    let config = Config {
        retry: Budget {
            elapsed_ms: 5_000,
            base_ms: 500,
            ceiling_ms: 2_000,
            offline_ms: 60_000,
            seed: 0,
        },
        ..auto()
    };
    let mut session = Session::new(config);
    session.prompt("hello");
    assert_eq!(pending_attempt(&session), Some(1));

    // First failure while online enters normal retrying backoff (500ms).
    session.reply(failed("ConnectFailed", 0));
    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.phase, Phase::Retrying);
    assert_eq!(status.retry.as_ref().unwrap().in_ms, 500);

    // Go offline after 100ms: backoff pauses, status becomes Phase::Offline,
    // no retry countdown is shown, and no doomed connect is fired at 500ms.
    session.ms += 100;
    session.feed(Input::Network { online: false });
    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.phase, Phase::Offline);
    assert!(status.retry.is_none());
    assert_eq!(
        session.machine.deadline(),
        Some(session.now().at.after(60_000))
    );

    // Advance 30s (6x the transient elapsed_ms budget!) while offline:
    // still paused, zero connect attempts fired.
    session.pass(30_000);
    session.feed(Input::Tick);
    assert_eq!(pending_attempt(&session), None);
    assert_eq!(
        session.machine.status(session.now().at).unwrap().phase,
        Phase::Offline
    );

    // Connectivity returns: wakes immediately (seed == 0) and fires attempt 2.
    session.feed(Input::Network { online: true });
    assert_eq!(pending_attempt(&session), Some(2));
    assert_eq!(session.machine.status(session.now().at).unwrap().attempt, 2);

    // A second failure still has transient elapsed budget left because the 30s
    // offline pause was NOT charged against elapsed_ms (only 100ms spent).
    session.reply(failed("LookupFailed", 0));
    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.phase, Phase::Retrying);
    assert_eq!(status.retry.as_ref().unwrap().attempt, 3);
    assert_eq!(status.retry.as_ref().unwrap().in_ms, 1_000);
}

#[test]
fn bounded_offline_cap_fails_cleanly_when_offline_persists() {
    let config = Config {
        retry: Budget {
            elapsed_ms: 10_000,
            base_ms: 500,
            ceiling_ms: 2_000,
            offline_ms: 5_000,
            seed: 0,
        },
        ..auto()
    };
    let mut session = Session::new(config);
    session.feed(Input::Network { online: false });
    session.prompt("hello");
    assert_eq!(pending_attempt(&session), Some(1));

    // Failure while already offline immediately enters Phase::Offline with
    // deadline capped at offline_ms (5_000ms).
    session.reply(failed("ConnectFailed", 0));
    assert_eq!(
        session.machine.status(session.now().at).unwrap().phase,
        Phase::Offline
    );
    assert_eq!(
        session.machine.deadline(),
        Some(session.now().at.after(5_000))
    );

    // Before the cap, nothing happens.
    session.pass(4_999);
    session.feed(Input::Tick);
    assert!(!session.machine.is_idle());
    assert_eq!(pending_attempt(&session), None);

    // Reaching the cap fails cleanly without firing a doomed connect attempt.
    session.pass(1);
    session.feed(Input::Tick);
    assert!(session.machine.is_idle());
    assert_eq!(pending_attempt(&session), None);
    assert_eq!(outcome(&session), Outcome::Failed);
}

#[test]
fn online_wakes_network_backoff_with_bounded_jitter() {
    let mut delays = Vec::new();

    for seed in [1u64, 42, 9999] {
        let config = Config {
            retry: Budget {
                elapsed_ms: 60_000,
                base_ms: 10_000,
                ceiling_ms: 30_000,
                offline_ms: 60_000,
                seed,
            },
            ..auto()
        };
        let mut session = Session::new(config);
        session.prompt("hello");

        session.reply(failed("TransportFailed", 0));
        session.feed(Input::Network { online: false });
        assert_eq!(
            session.machine.status(session.now().at).unwrap().phase,
            Phase::Offline
        );

        session.pass(5_000);
        let wake_at = session.now().at;
        session.feed(Input::Network { online: true });

        if pending_attempt(&session).is_some() {
            delays.push(0);
        } else {
            let due = session.machine.deadline().expect("jittered deadline");
            let delay = due.since(wake_at);
            assert!(
                delay <= RECONNECT_JITTER_MS,
                "reconnect delay {delay}ms exceeded bound {RECONNECT_JITTER_MS}ms"
            );
            delays.push(delay);
            session.pass(delay);
            session.feed(Input::Tick);
            assert_eq!(pending_attempt(&session), Some(2));
        }
    }

    // Distinct seeds do not all collapse to the exact same millisecond.
    assert!(
        delays.windows(2).any(|w| w[0] != w[1]),
        "expected distinct session seeds to spread reconnect delays: {delays:?}"
    );
}

#[test]
fn route_change_while_online_wakes_network_backoff_early() {
    let config = Config {
        retry: Budget {
            elapsed_ms: 60_000,
            base_ms: 30_000,
            ceiling_ms: 30_000,
            offline_ms: 60_000,
            seed: 0,
        },
        ..auto()
    };
    let mut session = Session::new(config);
    session.prompt("hello");

    // Stuck in a 30s backoff after a network fault.
    session.reply(failed("RequestTimeout", 0));
    assert_eq!(
        session.machine.deadline(),
        Some(session.now().at.after(30_000))
    );

    // Route change arrives 100ms later while online -> wakes immediately.
    session.ms += 100;
    session.feed(Input::Network { online: true });
    assert_eq!(pending_attempt(&session), Some(2));
}

#[test]
fn retry_after_and_provider_faults_are_not_overridden_by_network_events() {
    let config = Config {
        retry: Budget {
            elapsed_ms: 60_000,
            base_ms: 500,
            ceiling_ms: 30_000,
            offline_ms: 60_000,
            seed: 0,
        },
        ..auto()
    };

    // 1. 429 with Retry-After is NOT overridden by online/offline/route events.
    let mut session = Session::new(config.clone());
    session.prompt("hello");

    let mut limited = failed("HttpStatus", 429);
    limited.retry_after_ms = Some(15_000);
    session.reply(limited);
    let expected_due = session.now().at.after(15_000);
    assert_eq!(session.machine.deadline(), Some(expected_due));

    session.ms += 100;
    session.feed(Input::Network { online: false });
    assert_eq!(
        session.machine.status(session.now().at).unwrap().phase,
        Phase::Retrying
    );
    assert_eq!(session.machine.deadline(), Some(expected_due));

    session.ms += 100;
    session.feed(Input::Network { online: true });
    assert_eq!(pending_attempt(&session), None);
    assert_eq!(session.machine.deadline(), Some(expected_due));

    // 2. Provider 503 fault is NOT woken early by route changes.
    let mut provider = Session::new(config);
    provider.prompt("hello");

    provider.reply(failed("HttpStatus", 503));
    let expected_503 = provider.now().at.after(500);
    assert_eq!(provider.machine.deadline(), Some(expected_503));

    provider.ms += 50;
    provider.feed(Input::Network { online: true });
    assert_eq!(pending_attempt(&provider), None);
    assert_eq!(provider.machine.deadline(), Some(expected_503));
}

#[test]
fn stop_and_continue_during_offline_pause() {
    let config = Config {
        retry: Budget {
            elapsed_ms: 10_000,
            base_ms: 500,
            ceiling_ms: 2_000,
            offline_ms: 60_000,
            seed: 0,
        },
        ..auto()
    };

    // Stop during offline pause cancels cleanly.
    let mut stopping = Session::new(config.clone());
    stopping.prompt("hello");
    stopping.reply(failed("ConnectFailed", 0));
    stopping.feed(Input::Network { online: false });
    assert_eq!(
        stopping.machine.status(stopping.now().at).unwrap().phase,
        Phase::Offline
    );

    stopping.feed(Input::Stop);
    assert!(stopping.machine.is_idle());
    assert!(stopping.machine.deadline().is_none());
    assert_eq!(outcome(&stopping), Outcome::Cancelled);

    // Explicit Continue during offline pause wakes immediately and does not
    // charge the offline wait against the transient retry budget.
    let mut continuing = Session::new(config);
    continuing.prompt("hello");
    continuing.reply(failed("ConnectLimit", 0));
    continuing.feed(Input::Network { online: false });
    continuing.pass(20_000);
    assert_eq!(
        continuing
            .machine
            .status(continuing.now().at)
            .unwrap()
            .phase,
        Phase::Offline
    );

    continuing.feed(Input::Continue {
        attended: true,
        client: CLIENT.into(),
        key: 99,
    });
    assert_eq!(pending_attempt(&continuing), Some(2));
    assert_eq!(
        continuing
            .machine
            .status(continuing.now().at)
            .unwrap()
            .attempt,
        2
    );

    // Still has transient retry budget left after 20s offline pause.
    continuing.reply(failed("ConnectFailed", 0));
    assert_eq!(
        continuing
            .machine
            .status(continuing.now().at)
            .unwrap()
            .phase,
        Phase::Offline
    );
    assert!(continuing.machine.deadline().is_some());
    assert!(!continuing.machine.is_idle());

    // And a normal reply finishes cleanly once online.
    continuing.feed(Input::Network { online: true });
    assert_eq!(pending_attempt(&continuing), Some(3));
    continuing.reply(answer("back online"));
    assert!(continuing.machine.is_idle());
    assert_eq!(outcome(&continuing), Outcome::Completed);
}

#[test]
fn cumulative_offline_cap_bounds_repeated_offline_online_cycles() {
    let config = Config {
        retry: Budget {
            elapsed_ms: 10_000,
            base_ms: 500,
            ceiling_ms: 2_000,
            offline_ms: 10_000,
            seed: 0,
        },
        ..auto()
    };
    let mut session = Session::new(config);
    session.prompt("hello");

    // Cycle 1: fail online, go offline for 6_000ms (remaining offline budget: 4_000ms).
    session.reply(failed("ConnectFailed", 0));
    session.feed(Input::Network { online: false });
    session.pass(6_000);
    session.feed(Input::Network { online: true });
    assert_eq!(pending_attempt(&session), Some(2));
    assert_eq!(session.machine.status(session.now().at).unwrap().attempt, 2);

    // Cycle 2: fail again, go offline: deadline is capped at remaining 4_000ms, NOT 10_000ms.
    session.reply(failed("ConnectFailed", 0));
    session.feed(Input::Network { online: false });
    assert_eq!(
        session.machine.deadline(),
        Some(session.now().at.after(4_000))
    );

    // At 3_999ms still paused; at 4_000ms cumulative offline cap expires and fails cleanly.
    session.pass(3_999);
    session.feed(Input::Tick);
    assert!(!session.machine.is_idle());

    session.pass(1);
    session.feed(Input::Tick);
    assert!(session.machine.is_idle());
    assert_eq!(pending_attempt(&session), None);
    assert_eq!(outcome(&session), Outcome::Failed);
}

#[test]
fn summary_compaction_pauses_offline_wakes_to_compacting_and_respects_offline_cap() {
    use lh_core::record::Purpose;

    let make_compact_config = || Config {
        compact_threshold: Some(1),
        retry: Budget {
            elapsed_ms: 10_000,
            base_ms: 500,
            ceiling_ms: 2_000,
            offline_ms: 5_000,
            seed: 0,
        },
        ..auto()
    };

    // 1. Network fault during summary compaction pauses in Phase::Offline and
    //    wakes back to Phase::Compacting on online: true.
    let mut waking = Session::new(make_compact_config());
    waking.prompt("task");
    waking.reply(failed("ConnectFailed", 0));
    assert_eq!(waking.phase(), Some(Phase::Retrying));

    waking.feed(Input::Network { online: false });
    assert_eq!(waking.phase(), Some(Phase::Offline));

    waking.pass(2_000);
    waking.feed(Input::Network { online: true });
    assert_eq!(waking.phase(), Some(Phase::Compacting));
    assert_eq!(waking.machine.status(waking.now().at).unwrap().attempt, 2);
    let (id, req) = waking.request_body();
    assert_eq!(req.purpose, Purpose::Summary);
    assert_eq!(req.attempt, 2);

    waking.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("compact summary")),
    });
    waking.reply(answer("done"));
    assert_eq!(outcome(&waking), Outcome::Completed);

    // 2. When offline_ms expires during summary compaction, it fails cleanly
    //    via compact_failed without firing a doomed connect attempt.
    let mut expired = Session::new(make_compact_config());
    expired.feed(Input::Network { online: false });
    expired.prompt("task");
    expired.reply(failed("ConnectFailed", 0));
    assert_eq!(expired.phase(), Some(Phase::Offline));

    expired.pass(5_000);
    expired.feed(Input::Tick);
    // Auto-compaction failure falls through to reply request (since context fits)
    // or ends cleanly; either way it is no longer stuck in Phase::Offline.
    assert_ne!(expired.phase(), Some(Phase::Offline));
}
