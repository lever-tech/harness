//! Checked state and view state share one fold, including rejection boundaries.
use super::common::*;
use lh_client::{
    protocol::{CacheOutcome, Glance},
    record::Record,
};
use lh_core::time::Wall;
use lh_core::{
    conversation::End,
    model::CacheTtl,
    record::{Attempt, Purpose},
    usage::Usage,
};
use lh_session::fold::State;
use serde_json::json;

/// The wall the test clock runs on: `tests/integration/common.rs` sets it.
const WALL: u64 = 1_700_000_000_000;

/// What a provider counted of one request: the prompt it took, and what of it
/// came from its cache or went into one. `None` is a count the wire leaves
/// out, as one that counts no cache does.
fn reported(prompt: u64, read: Option<u64>, wrote: Option<u64>) -> Usage {
    Usage {
        prompt_tokens: prompt,
        completion_tokens: 1,
        cached_tokens: read,
        cache_write_tokens: wrote,
        cache_write_1h_tokens: None,
        reasoning_tokens: None,
        cost_usd: None,
    }
}

/// The record of a request that went out `started` after a session began and
/// took `took` to answer, with what the provider counted of it.
fn tried(prompt: u64, read: Option<u64>, wrote: Option<u64>, started: u64, took: u64) -> Record {
    Record::Attempt(Attempt {
        purpose: Purpose::Reply,
        attempt: 0,
        http_status: 200,
        error: None,
        detail: None,
        at: None,
        bytes: 1,
        ms: took,
        retry_ms: None,
        output_ms: None,
        answer_ms: None,
        usage: Some(reported(prompt, read, wrote)),
        timings: None,
        body_sha256: String::new(),
        unsent_thinking: 0,
        cost_usd_estimate: None,
        cold_usd_estimate: Some(0.5),
        ended_unix_ms: Some(Wall::from_millis(WALL + started + took)),
    })
}

/// A session's log, its frame stating a five-minute cache and no request yet.
fn stated() -> Vec<Record> {
    let mut log = opening();
    let Record::Frame(frame) = &mut log[1] else {
        unreachable!("the opening log holds a frame")
    };
    frame.cache_ttl = Some(CacheTtl::FiveMinutes);

    log
}

#[test]
fn the_compaction_trigger_is_distinct_from_the_models_window() {
    let mut config = auto();
    let session = Session::new(config.clone());
    assert_eq!(session.machine.model_window(), None);
    assert_eq!(session.machine.compaction_threshold(), None);

    // Both the hard request window and the earlier auto-compaction trigger
    // come from the owner; the status border uses the trigger.
    let mut log = opening();
    let Record::Frame(frame) = &mut log[1] else {
        unreachable!("the opening log holds a frame");
    };
    frame.max_tokens = Some(64_000);

    config.context_tokens = Some(200_000);
    config.compact_threshold = Some(120_000);
    let session = Session::resumed(config, log);
    assert_eq!(session.machine.model_window(), Some(200_000));
    assert_eq!(session.machine.compaction_threshold(), Some(120_000));
}

#[test]
fn refused_records_cannot_change_the_queue_or_usage() {
    let mut session = Session::new(auto());
    session.prompt("task");
    session.prompt("queued");

    let mut reply = calls(&[("one", "echo hello")]);
    reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 123, "completion_tokens": 10
        }))
        .unwrap(),
    );
    session.reply(reply);

    let mut state = State::replay(&session.log).unwrap();
    let before = state.glance().clone();
    let next = state.next();
    let measured_len = state.measured_len();
    assert_eq!(before.queue.len(), 1);
    assert_eq!(before.measured.unwrap().prompt_tokens, 123);

    let mut attempt = session
        .log
        .iter()
        .find_map(|record| match record {
            Record::Attempt(attempt) => Some(attempt.clone()),
            _ => None,
        })
        .unwrap();
    attempt.attempt = 0;

    let refused = [
        Record::Withdrawn {
            inputs: vec![before.queue[0].id, 999],
        },
        Record::Input(before.queue[0].clone()),
        Record::Attempt(attempt),
    ];
    for record in refused {
        assert!(state.apply(&record).is_err());
        assert_eq!(state.glance(), &before);
        assert_eq!(state.next(), next);
        assert_eq!(state.measured_len(), measured_len);
    }
}

#[test]
fn every_checked_prefix_has_the_same_glance_as_a_view() {
    let mut session = Session::new(auto());
    session.prompt("task");
    session.prompt("followup");

    let mut reply = calls(&[("one", "echo hello")]);
    reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 123, "completion_tokens": 10
        }))
        .unwrap(),
    );
    session.reply(reply);
    session.ran("one", End::exited(0));
    session.reply(answer("done"));

    let mut state = State::default();
    let mut view = Glance::default();
    for record in &session.log {
        state.apply(record).unwrap();
        view.apply(record);
        assert_eq!(state.glance(), &view);
        assert_eq!(state.queue(), view.queue);
        assert_eq!(state.usage(), &view.usage);
        assert_eq!(state.measured(), view.measured.as_ref());
        assert_eq!(state.turns(), view.turns);
    }
}

#[test]
fn replacing_the_projection_resets_the_measurement_for_owner_and_view() {
    use lh_client::record::{Edit, EditKind, Entry};

    let mut session = Session::new(auto());
    session.prompt("task");
    let mut reply = answer("done");
    reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 123, "completion_tokens": 10
        }))
        .unwrap(),
    );
    session.reply(reply);

    let source = session.machine.state().context()[0].source;
    let replacements = [
        Record::Frame(session.machine.state().frame().unwrap().clone()),
        Record::Edit(Edit {
            kind: EditKind::Manual,
            entries: vec![Entry::Keep(source)],
            frame: None,
        }),
        Record::Rewind { to: source.seq },
    ];

    for record in replacements {
        let mut state = State::replay(&session.log).unwrap();
        let mut view = Glance::of(&session.log);
        assert!(state.measured().is_some());

        assert_eq!(view.cache_outcome, Some(CacheOutcome::Unknown));

        state.apply(&record).unwrap();
        view.apply(&record);
        assert_eq!(state.glance(), &view);
        assert!(view.measured.is_none());
        assert!(view.cache_outcome.is_none());
        assert_eq!(state.measured_len(), 0);
    }
}

#[test]
fn metered_unpriced_tokens_and_unmetered_failures_are_distinct() {
    let mut session = Session::new(auto());
    session.prompt("task");
    let mut reply = answer("done");
    reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 100, "completion_tokens": 23
        }))
        .unwrap(),
    );
    session.reply(reply);
    let usage = session.machine.state().usage();
    assert_eq!(usage.unpriced_tokens, 123);
    assert!(!usage.unmetered);

    session.prompt("fail");
    session.reply(failed("BadRequest", 400));
    let usage = session.machine.state().usage();
    assert_eq!(usage.unpriced_tokens, 123);
    assert!(usage.unmetered);
    assert_eq!(State::replay(&session.log).unwrap().usage(), usage);
}

#[test]
fn a_priced_cancel_is_metered_but_a_broken_exchange_has_an_unknown_suffix() {
    for (error, unmetered) in [("Cancelled", false), ("BadRequest", true)] {
        let mut session = Session::new(auto());
        session.prompt("task");
        let mut exchange = failed(error, 400);
        exchange.usage = Some(
            serde_json::from_value(json!({
                "prompt_tokens": 100, "completion_tokens": 23, "cost": 0.2
            }))
            .unwrap(),
        );
        session.reply(exchange);
        let usage = session.machine.state().usage();
        assert_eq!(usage.unpriced_tokens, 0);
        assert_eq!(usage.unmetered, unmetered);
        assert_eq!(usage.cost_usd, 0.2);
    }
}

#[test]
fn a_session_is_called_by_the_first_prompt_a_turn_took() {
    let mut session = Session::new(auto());
    session.prompt("\n  fix the retry loop  \nin the owner");
    session.prompt("queued meanwhile");

    let view = Glance::of(&session.log);
    assert_eq!(view.opening.as_deref(), Some("fix the retry loop"));
    assert_eq!(State::replay(&session.log).unwrap().glance(), &view);

    // Until a turn takes it, a prompt may be given back, and calls nothing.
    let taken = session
        .log
        .iter()
        .position(|record| matches!(record, Record::Message { input: Some(_), .. }))
        .unwrap();
    let before = Glance::of(&session.log[..taken]);
    assert_eq!(before.queue.len(), 1);
    assert_eq!(before.opening, None);
}

#[test]
fn the_count_runs_from_when_the_provider_got_the_prefix() {
    let mut log = stated();
    log.push(tried(100, Some(40), None, 1_000, 900));

    // The request took 900ms to answer, and the provider counted the cache
    // from when it got the prompt: the end has spent that much of it.
    let glance = Glance::of(&log);
    assert_eq!(glance.measured_ms, Wall::from_millis(WALL + 1_000));
}

#[test]
fn a_request_that_found_the_cache_is_a_hit() {
    let mut log = stated();
    log.push(tried(100, Some(40), None, 1_000, 500));

    assert_eq!(Glance::of(&log).cache_outcome, Some(CacheOutcome::Hit));
}

#[test]
fn a_request_that_wrote_the_prefix_again_leaves_a_warm_one() {
    let mut log = stated();
    log.push(tried(100, Some(0), Some(100), 1_000, 500));

    assert_eq!(Glance::of(&log).cache_outcome, Some(CacheOutcome::Wrote));
}

#[test]
fn a_miss_after_a_shorter_prompt_is_rebuilt() {
    let mut log = stated();
    log.push(tried(100, Some(40), None, 1_000, 500));
    log.push(tried(40, Some(0), None, 2_000, 500));

    assert_eq!(Glance::of(&log).cache_outcome, Some(CacheOutcome::Rebuilt));
}

#[test]
fn a_miss_after_a_record_made_the_context_anew_is_rebuilt() {
    let mut log = stated();
    log.push(tried(100, Some(40), None, 1_000, 500));
    log.push(Record::Rewind { to: 1 });
    log.push(tried(100, Some(0), None, 2_000, 500));

    assert_eq!(Glance::of(&log).cache_outcome, Some(CacheOutcome::Rebuilt));
}

#[test]
fn a_miss_after_the_countdown_ran_out_is_lapsed() {
    let mut log = stated();
    log.push(tried(100, Some(40), None, 1_000, 500));
    log.push(tried(100, Some(0), None, 1_000 + 300_000, 500));

    assert_eq!(Glance::of(&log).cache_outcome, Some(CacheOutcome::Lapsed));
}

#[test]
fn a_miss_with_nothing_changed_before_it_is_unexplained() {
    let mut log = stated();
    log.push(tried(100, Some(40), None, 1_000, 500));
    log.push(tried(100, Some(0), None, 1_000 + 299_999, 500));

    assert_eq!(
        Glance::of(&log).cache_outcome,
        Some(CacheOutcome::Unexplained)
    );
}

#[test]
fn the_first_request_of_a_session_has_no_cache_it_could_have_missed() {
    // OpenAI's shape: the cache is counted, a write is not, and the first
    // request of a session reads nothing because there is nothing yet to
    // read. That is a cold start, not a cache lh saw go.
    let mut first = stated();
    first.push(tried(100, Some(0), None, 1_000, 500));
    assert_eq!(
        Glance::of(&first).cache_outcome,
        Some(CacheOutcome::Unknown)
    );

    // The same shape after a request that measured the cache is a miss with
    // no cause lh's records hold.
    let mut later = stated();
    later.push(tried(100, Some(40), None, 1_000, 500));
    later.push(tried(100, Some(0), None, 2_000, 500));
    assert_eq!(
        Glance::of(&later).cache_outcome,
        Some(CacheOutcome::Unexplained)
    );

    // A write counted at the first request is a prefix kept for the next.
    let mut wrote = stated();
    wrote.push(tried(100, Some(0), Some(100), 1_000, 500));
    assert_eq!(Glance::of(&wrote).cache_outcome, Some(CacheOutcome::Wrote));
}

#[test]
fn a_provider_that_counts_no_cache_leaves_the_countdown_alone() {
    let mut log = stated();
    log.push(tried(100, None, None, 1_000, 500));

    assert_eq!(Glance::of(&log).cache_outcome, Some(CacheOutcome::Unknown));
}

#[test]
fn a_record_that_makes_the_context_anew_lets_go_of_what_was_read() {
    let mut log = stated();
    log.push(tried(100, Some(40), None, 1_000, 500));
    assert!(Glance::of(&log).cache_outcome.is_some());

    log.push(Record::Rewind { to: 1 });
    assert_eq!(Glance::of(&log).cache_outcome, None);
}
