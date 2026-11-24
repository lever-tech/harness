use super::common::*;
use lh_core::status::Phase;
use lh_session::{
    machine::{Config, Effect, Input},
    record::{Outcome, Record},
    retry::{Budget, PROBE_MS},
};

fn session(offline_ms: u64) -> Session {
    let retry = Budget {
        elapsed_ms: 5_000,
        base_ms: 500,
        ceiling_ms: 2_000,
        offline_ms,
        seed: 0,
    };
    let mut session = Session::new(Config { retry, ..auto() });
    session.prompt("hello");
    session
}

/// Answers the one probe the machine asked for.
fn probe(session: &mut Session, online: bool) {
    let probes = session
        .effects
        .iter()
        .filter(|e| matches!(e, Effect::Probe));
    assert_eq!(probes.count(), 1, "one probe is asked");
    session
        .effects
        .retain(|effect| !matches!(effect, Effect::Probe));
    session.feed(Input::Probed { online });
}

/// Lets the next probe come due, and answers it.
fn wait(session: &mut Session, ms: u64, online: bool) {
    session.pass(ms);
    session.feed(Input::Tick);
    probe(session, online);
}

fn pending(session: &Session) -> Option<u32> {
    session.effects.iter().find_map(|effect| match effect {
        Effect::Request { request, .. } => Some(request.attempt),
        _ => None,
    })
}

fn retry_in(session: &Session) -> u64 {
    let status = session.machine.status(session.now().at).unwrap();
    status.retry.unwrap().in_ms
}

#[test]
fn an_unreachable_network_pauses_the_budget_until_a_probe_finds_it() {
    let mut session = session(60_000);
    session.reply(failed("ConnectFailed", 0));
    assert_eq!(session.phase(), Some(Phase::Retrying));

    probe(&mut session, false);
    assert_eq!(session.phase(), Some(Phase::Offline));

    // Thirty seconds offline, six times the elapsed budget: a probe every
    // few seconds, and neither an attempt nor a record.
    let records = session.log.len();
    for _ in 0..10 {
        wait(&mut session, PROBE_MS, false);
    }
    assert_eq!(session.log.len(), records);
    assert_eq!(pending(&session), None);
    assert_eq!(session.phase(), Some(Phase::Offline));

    wait(&mut session, PROBE_MS, true);
    assert_eq!(pending(&session), Some(2));

    // The pause cost no budget: the next wait is the second step.
    session.reply(failed("LookupFailed", 0));
    assert_eq!(retry_in(&session), 1_000);
    probe(&mut session, true);
    assert_eq!(session.phase(), Some(Phase::Retrying));
}

#[test]
fn time_offline_is_capped_across_pauses_and_a_stop_ends_one() {
    let mut session = session(5_000);
    session.reply(failed("ConnectFailed", 0));
    probe(&mut session, false);
    wait(&mut session, PROBE_MS, true);

    // Of the cap's five seconds, two are left.
    session.reply(failed("TransportFailed", 0));
    probe(&mut session, false);
    session.pass(1_999);
    session.feed(Input::Tick);
    assert_eq!(session.phase(), Some(Phase::Offline));

    session.pass(1);
    session.feed(Input::Tick);
    assert!(session.machine.is_idle());
    assert_eq!(pending(&session), None);
    assert_eq!(outcome(&session), Outcome::Failed);

    let mut stopped = self::session(60_000);
    stopped.reply(failed("ConnectFailed", 0));
    probe(&mut stopped, false);
    stopped.feed(Input::Stop);
    assert_eq!(outcome(&stopped), Outcome::Cancelled);
}

#[test]
fn a_connection_sleep_cut_is_retried_at_once_and_uncounted() {
    let mut session = session(60_000);
    session.reply(failed("Suspended", 0));
    assert_eq!(session.machine.deadline(), Some(session.now().at));

    session.feed(Input::Tick);
    assert_eq!(pending(&session), Some(2));
    let named = session.log.iter().rev().find_map(|record| match record {
        Record::Attempt(attempt) => attempt.error.clone(),
        _ => None,
    });
    assert_eq!(named.as_deref(), Some("Suspended"));

    // The count did not grow, and a provider's fault asks no probe.
    session.reply(failed("HttpStatus", 503));
    assert_eq!(retry_in(&session), 500);
    assert!(!session.has(|effect| matches!(effect, Effect::Probe)));
}
