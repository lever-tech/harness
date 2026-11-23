//! Compaction stages driven by values, including every failure boundary.
use super::common::*;
use lh_core::{
    compaction::{Policy, estimate, overhead},
    conversation::{Message, PROMPT_LIMIT, Prompt, Replay, Role, Status},
    error::{Error, Fact},
    model::Wire,
    record::Purpose,
    status::Phase,
    usage::Usage,
};
use lh_session::{
    fold::State,
    machine::{Config, Delta, Effect, Input},
    record::{EditKind, Entry, Outcome, Record},
};
use serde_json::json;

fn compact_config() -> Config {
    Config {
        compact_threshold: Some(1),
        compaction: Policy {
            tail_tokens: 0,
            ..Policy::default()
        },
        ..auto()
    }
}

fn send(session: &mut Session, id: u64, exchange: lh_session::machine::Exchange) {
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(exchange),
    });
}

fn edits(session: &Session) -> usize {
    session
        .log
        .iter()
        .filter(|record| matches!(record, Record::Edit(_)))
        .count()
}

fn history() -> Vec<Record> {
    let mut session = Session::new(auto());
    session.prompt("old request");
    session.reply(answer(&"old answer ".repeat(3000)));
    session.log
}

#[test]
fn a_summary_is_one_stable_edit_and_continues_through_step() {
    let mut cfg = compact_config();
    cfg.compaction.summary_model = Some("summarizer".into());
    let mut session = Session::new(cfg);
    session.prompt("task");
    // The context begins with the note of what the session works with.
    let original = session.machine.state().context()[1].source;
    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);
    assert_eq!(request.frame.model, "summarizer");
    assert_eq!(session.machine.state().frame().unwrap().model, "m");
    assert_eq!(request.messages.len(), 3);
    assert_eq!(session.phase(), Some(Phase::Compacting));
    session.pass(70);
    session.feed(Input::Delta {
        request: id,
        delta: Delta::Text("hidden".into()),
    });
    assert_eq!(session.phase(), Some(Phase::Compacting));
    assert!(!session.has(|effect| matches!(effect, Effect::Live(_))));
    let mut summary = Message::text(Role::Assistant, "summary only".into());
    summary.reasoning = Some("discard".into());
    send(&mut session, id, said(summary));
    assert_eq!(edits(&session), 1);
    let edit_seq = session
        .log
        .iter()
        .position(|record| matches!(record, Record::Edit(_)))
        .unwrap();
    let Record::Edit(edit) = &session.log[edit_seq] else {
        unreachable!()
    };
    assert_eq!(edit.kind, EditKind::Compaction);
    assert!(edit.frame.is_none());
    // The edit writes the checkpoint and the note, and keeps the prompt.
    assert_eq!(edit.entries.len(), 3);
    assert_eq!(edit.entries[2], Entry::Keep(original));
    let Entry::New(checkpoint) = &edit.entries[0] else {
        panic!("checkpoint first")
    };
    assert_eq!(checkpoint.content.as_deref(), Some("summary only"));
    assert_eq!(checkpoint.prompt, Some(Prompt::Checkpoint));
    assert!(checkpoint.reasoning.is_none());
    let (reply_id, reply) = session.request_body();
    assert_eq!(reply.purpose, Purpose::Reply);
    assert_eq!(session.phase(), Some(Phase::Requested));
    assert_eq!(reply.frame.model, "m");
    // The wire frames a checkpoint for the provider; the request carries it as stored.
    assert_eq!(reply.messages[0].content.as_deref(), Some("summary only"));
    assert_eq!(reply.messages[0].prompt, Some(Prompt::Checkpoint));
    // The note went with what was summarized: the context the checkpoint
    // begins says it again before the prompt it keeps, as the first did,
    // and that is no new work to summarize.
    assert_eq!(reply.messages.len(), 3);
    assert_eq!(reply.messages[1].prompt, Some(Prompt::Note));
    assert_eq!(reply.messages[1].content, request.messages[0].content);
    assert_eq!(reply.messages[2].content.as_deref(), Some("task"));
    send(&mut session, reply_id, answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
    let done = session.log.last().unwrap();
    let Record::Done(done) = done else {
        unreachable!()
    };
    assert!(done.timing.valid());
    let state = State::replay(&session.log).unwrap();
    assert_eq!(state.context()[0].source.seq, edit_seq as u64);
    assert_eq!(state.context_at(edit_seq as u64).unwrap().len(), 3);
    let mut rewound = state;
    rewound.apply(&Record::Rewind { to: original.seq }).unwrap();
    assert_eq!(rewound.context().len(), 2);
    assert_eq!(rewound.context()[1].source, original);
    assert_eq!(rewound.note(), None);
}

#[test]
fn provider_measurement_plus_batch_additions_triggers_compaction() {
    let mut cfg = compact_config();
    cfg.compact_threshold = Some(1000);
    let mut session = Session::new(cfg);
    session.prompt("task");
    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    let mut reply = calls(&[("one", "echo hello")]);
    reply.usage = Some(
        serde_json::from_value::<Usage>(json!({
            "prompt_tokens": 999, "completion_tokens": 7
        }))
        .unwrap(),
    );
    send(&mut session, id, reply);
    assert_eq!(session.machine.state().measured_len(), 2);
    assert_eq!(edits(&session), 0);
    session.ran("one", Status::Exited);
    assert_eq!(session.request_body().1.purpose, Purpose::Summary);
}

#[test]
fn a_counted_context_below_the_window_compacts_despite_opaque_replay() {
    // Opaque replay weighs its sealed size in the local estimate, but the
    // provider counted the prompt it was part of. The replay is spread over
    // several atoms, so halving the estimate still leaves it over the window.
    let mut written = Session::new(auto());
    for turn in 0..6 {
        written.prompt(&format!("task {turn}"));
        let (id, request) = written.request_body();
        assert_eq!(request.purpose, Purpose::Reply);
        let mut message = Message::text(Role::Assistant, "answer".into());
        message.provider_state = Some(Replay::new(
            Wire::OpenaiResponses,
            vec![json!({"type": "reasoning", "encrypted_content": "x".repeat(600_000)})],
        ));
        send(&mut written, id, said(message));
    }

    written.prompt("again");
    let (id, request) = written.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    let mut reply = answer("done");
    reply.usage = Some(
        serde_json::from_value::<Usage>(json!({"prompt_tokens": 240_000, "completion_tokens": 7}))
            .unwrap(),
    );
    send(&mut written, id, reply);

    let mut cfg = auto();
    cfg.context_tokens = Some(272_000);
    let mut session = Session::resumed(cfg, written.log);
    let context: Vec<_> = (session.machine.state().context().iter())
        .map(|slot| (*slot.message).clone())
        .collect();
    assert!(
        estimate(&context) > 544_000,
        "the estimate alone would refuse"
    );

    session.feed(Input::Compact {
        client: CLIENT.into(),
        key: 7,
        focus: None,
    });
    let (_, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);
}

#[test]
fn queued_large_input_is_checked_before_the_next_reply_request() {
    let mut cfg = compact_config();
    cfg.compact_threshold = Some(1000);
    let mut session = Session::new(cfg);
    session.prompt("task");
    session.prompt(&"more ".repeat(1000));
    session.reply(answer("first"));
    assert_eq!(session.request_body().1.purpose, Purpose::Summary);
}

#[test]
fn invalid_summaries_leave_context_unchanged_and_fitting_context_can_continue() {
    for summary in [
        answer(" "),
        calls(&[("bad", "echo no")]),
        failed("IncompleteResponse", 200),
    ] {
        let mut session = Session::new(compact_config());
        session.prompt("task");
        session.reply(summary);
        assert_eq!(edits(&session), 0);
        assert_eq!(session.machine.state().context().len(), 2);
        assert_eq!(session.request_body().1.purpose, Purpose::Reply);
    }
}

#[test]
fn known_oversized_context_never_goes_back_to_the_model() {
    let mut cfg = compact_config();
    cfg.context_tokens = Some(100);
    let mut session = Session::resumed(cfg, history());
    session.prompt("continue");
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(edits(&session), 0);
    assert_eq!(session.machine.state().context().len(), 4);
}

#[test]
fn summary_failure_with_a_known_oversized_original_stops() {
    let mut cfg = compact_config();
    cfg.context_tokens = Some(1200);
    let mut session = Session::resumed(cfg, history());
    // The input reduction can drop the old answer once a newer user exists.
    session.prompt("continue");
    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);
    send(&mut session, id, failed("BadRequest", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(edits(&session), 0);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
}

#[test]
fn overflow_reduces_once_then_stops_without_an_edit() {
    let mut session = Session::resumed(compact_config(), history());
    session.prompt("continue");
    let (first, request) = session.request_body();
    send(&mut session, first, failed("ContextTooLarge", 400));
    let (second, reduced) = session.request_body();
    assert!(reduced.messages.len() < request.messages.len());
    send(&mut session, second, failed("ContextLengthExceeded", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(edits(&session), 0);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
    let attempts: Vec<_> = session
        .log
        .iter()
        .filter_map(|record| match record {
            Record::Attempt(attempt) if attempt.purpose == Purpose::Summary => Some(attempt),
            _ => None,
        })
        .collect();
    assert_eq!(attempts.len(), 2);
}

#[test]
fn irreducible_overflow_never_repeats_identical_input() {
    // A frame that offers no tool has nothing to say of one: the prompt is
    // all the context holds.
    let mut bare = opening();
    let Record::Frame(frame) = &mut bare[1] else {
        panic!("the frame comes second");
    };
    frame.tools.clear();

    let mut session = Session::resumed(compact_config(), bare);
    session.prompt("task");
    assert_eq!(session.machine.state().context().len(), 1);
    session.reply(failed("ContextTooLarge", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
}

#[test]
fn manual_compaction_is_a_standalone_turn_and_focus_augments_the_prompt() {
    let mut session = Session::resumed(auto(), history());
    session.feed(Input::Compact {
        client: CLIENT.into(),
        key: 7,
        focus: Some("retain paths".into()),
    });
    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);
    let instruction = request.messages.last().unwrap().content.as_deref().unwrap();
    assert!(instruction.contains("Summarize"));
    assert!(instruction.contains("Additional focus from the user:\nretain paths"));
    send(&mut session, id, answer("checkpoint"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
    assert_eq!(edits(&session), 1);
    session.feed(Input::Compact {
        client: CLIENT.into(),
        key: 7,
        focus: None,
    });
    assert!(session.has(
        |effect| matches!(effect, Effect::Refused { client, key: 7, error } if client == CLIENT && error.name() == "NothingToCompact")
    ));
}

#[test]
fn manual_busy_is_unkeyed_and_stop_cancels_without_mutation() {
    let mut session = Session::new(compact_config());
    session.prompt("task");
    session.feed(Input::Compact {
        client: CLIENT.into(),
        key: 7,
        focus: None,
    });
    assert!(
        session.has(
            |effect| matches!(effect, Effect::Refused { client, key: 7, error } if client == CLIENT && error.name() == "SessionBusy")
        )
    );
    session.feed(Input::Stop);
    assert_eq!(session.phase(), Some(Phase::Stopping));
    assert!(session.has(|effect| matches!(effect, Effect::Abort { .. })));
    session.reply(cancelled("summary fragment"));
    assert_eq!(outcome(&session), Outcome::Cancelled);
    assert_eq!(edits(&session), 0);
    assert_eq!(session.machine.state().context().len(), 2);
}

#[test]
fn transient_summary_failure_uses_shared_backoff_and_stop() {
    let mut session = Session::new(compact_config());
    session.prompt("task");
    session.reply(failed("HttpStatus", 503));
    assert_eq!(session.phase(), Some(Phase::Retrying));
    assert!(session.machine.deadline().is_some());
    session.pass(500);
    session.feed(Input::Tick);
    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);
    assert_eq!(request.attempt, 2);
    assert_eq!(session.phase(), Some(Phase::Compacting));
    send(&mut session, id, answer("summary"));
    session.reply(answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);

    let mut stopped = Session::new(compact_config());
    stopped.prompt("task");
    stopped.reply(failed("HttpStatus", 503));
    stopped.feed(Input::Stop);
    assert_eq!(outcome(&stopped), Outcome::Cancelled);
}

#[test]
fn manual_failure_and_prompt_limits_are_bounded() {
    let mut session = Session::resumed(auto(), history());
    session.feed(Input::Compact {
        client: CLIENT.into(),
        key: 7,
        focus: Some("x".repeat(PROMPT_LIMIT)),
    });
    assert_eq!(outcome(&session), Outcome::Failed);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
    session.feed(Input::Compact {
        client: CLIENT.into(),
        key: 7,
        focus: None,
    });
    session.reply(failed(Error::EMPTY_RESPONSE, 200));
    // Empty responses are transient; stop the bounded shared retry.
    session.feed(Input::Stop);
    assert_eq!(outcome(&session), Outcome::Cancelled);
    assert_eq!(edits(&session), 0);
}

#[test]
fn summary_usage_does_not_replace_the_context_measurement_and_frame_clears_it() {
    let mut session = Session::new(auto());
    session.prompt("task");
    let mut reply = answer("answer");
    reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 123, "completion_tokens": 10
        }))
        .unwrap(),
    );
    session.reply(reply);
    assert_eq!(
        session.machine.state().measured().unwrap().prompt_tokens,
        123
    );
    session.feed(Input::Compact {
        client: CLIENT.into(),
        key: 7,
        focus: None,
    });
    let mut summary = failed("HttpStatus", 400);
    summary.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 9999, "completion_tokens": 99
        }))
        .unwrap(),
    );
    session.reply(summary);
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(
        session.machine.state().measured().unwrap().prompt_tokens,
        123
    );
    let mut state = State::replay(&session.log).unwrap();
    let frame = state.frame().unwrap().clone();
    state.apply(&Record::Frame(frame)).unwrap();
    assert!(state.measured().is_none());
    assert_eq!(state.measured_len(), 0);
}

#[test]
fn retry_cannot_send_oversized_partial_output() {
    let mut cfg = auto();
    cfg.context_tokens = Some(1000);
    let mut session = Session::new(cfg);
    session.prompt("task");
    let mut failure = failed("IncompleteStream", 200);
    failure.content = "partial ".repeat(2000);
    session.reply(failure);
    session.pass(500);
    session.feed(Input::Tick);
    assert_eq!(outcome(&session), Outcome::Failed);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
}

#[test]
fn a_prompt_during_a_summary_stays_queued_and_stale_replies_are_ignored() {
    let mut session = Session::new(compact_config());
    session.prompt("task");
    let (id, _) = session.request_body();
    session.prompt("followup");
    assert_eq!(session.machine.state().queue().len(), 1);
    send(&mut session, id + 99, answer("stale"));
    assert_eq!(edits(&session), 0);
    send(&mut session, id, answer("summary"));
    // The queued input is new work, so it may trigger a second summary.
    let (next, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);
    send(&mut session, next, answer("updated summary"));
    assert_eq!(session.request_body().1.purpose, Purpose::Reply);
    assert_eq!(session.machine.state().queue().len(), 0);
}

#[test]
fn compact_refusals_echo_the_sender_without_logging_or_deduplication() {
    let mut session = Session::new(auto());
    let before = session.log.len();

    for _ in 0..2 {
        session.feed(Input::Compact {
            client: "control sender".into(),
            key: 99,
            focus: None,
        });
    }

    let refusals = session
        .effects
        .iter()
        .filter(|effect| {
            matches!(effect,
                Effect::Refused { client, key: 99, error }
                    if client == "control sender" && error.name() == "NothingToCompact"
            )
        })
        .count();
    assert_eq!(refusals, 2);
    assert_eq!(session.log.len(), before);
    assert!(!session.machine.state().taken("control sender", 99));
}

#[test]
fn compaction_context_matches_estimate_and_overhead_across_measurement_and_resets() {
    let expected_context = |state: &State| -> u64 {
        let context = state.context();
        let measured = state.measured();
        let start = measured.map_or(0, |_| state.measured_len());
        let unmeasured: Vec<Message> = context[start..]
            .iter()
            .map(|slot| (*slot.message).clone())
            .collect();
        let additions = estimate(&unmeasured);

        let base = match measured {
            Some(usage) => usage.prompt_tokens,
            None => {
                let frame = state.frame().expect("frame present");
                estimate(&[frame.system()]).saturating_add(overhead(frame))
            }
        };

        base.saturating_add(additions)
    };

    let mut cfg = auto();
    cfg.compact_threshold = Some(100_000);
    let mut session = Session::new(cfg.clone());

    // Unmeasured: frame overhead + all context slots.
    session.prompt("first prompt");
    assert!(session.machine.state().measured().is_none());
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    // Measured reply: provider prompt_tokens + unmeasured assistant reply.
    let mut first_reply = answer("first answer");
    first_reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 500, "completion_tokens": 20
        }))
        .unwrap(),
    );
    session.reply(first_reply);
    assert_eq!(
        session.machine.state().measured().unwrap().prompt_tokens,
        500
    );
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    // Another prompt extends the unmeasured tail on top of the measured base.
    session.prompt("second prompt with extra words");
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );
    let mut second_reply = answer("second answer");
    second_reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 750, "completion_tokens": 30
        }))
        .unwrap(),
    );
    session.reply(second_reply);
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );
    let before_compact_seq = session.log.len() as u64 - 1;

    // Record::Edit via manual compaction resets measurement to unmeasured estimate.
    session.feed(Input::Compact {
        client: CLIENT.into(),
        key: 50,
        focus: None,
    });
    session.reply(answer("compact summary"));
    assert!(session.machine.state().measured().is_none());
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    // Re-measure, then Record::Rewind resets measurement.
    session.prompt("after compact");
    let mut third_reply = answer("third answer");
    third_reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 900, "completion_tokens": 15
        }))
        .unwrap(),
    );
    session.reply(third_reply);
    assert_eq!(
        session.machine.state().measured().unwrap().prompt_tokens,
        900
    );
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    session.feed(Input::Rewind {
        client: CLIENT.into(),
        key: 51,
        to: before_compact_seq,
    });
    assert!(session.machine.state().measured().is_none());
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    // Record::Frame resets measurement and updates frame overhead.
    session.prompt("before frame");
    let mut fourth_reply = answer("fourth answer");
    fourth_reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 1100, "completion_tokens": 25
        }))
        .unwrap(),
    );
    session.reply(fourth_reply);
    assert_eq!(
        session.machine.state().measured().unwrap().prompt_tokens,
        1100
    );

    let mut log = session.log.clone();
    let mut updated_frame = session.machine.state().frame().unwrap().clone();
    updated_frame.instructions = "updated instructions with more tokens".into();
    updated_frame.tools.push(json!({
        "name": "extra_tool",
        "description": "extra tool definition for overhead"
    }));
    log.push(Record::Frame(updated_frame));

    let resumed = Session::resumed(cfg, log);
    assert!(resumed.machine.state().measured().is_none());
    assert_eq!(
        resumed.machine.compaction_context(),
        Some(expected_context(resumed.machine.state()))
    );
}

fn failure_error(session: &Session) -> Option<&str> {
    session.log.iter().rev().find_map(|record| match record {
        Record::Done(done) => done.failure.as_ref().and_then(|f| f.error.as_deref()),
        _ => None,
    })
}

fn provider_overflow() -> lh_session::machine::Exchange {
    let error = Error::new("ProviderError").with(Fact::Reason(
        "This model's maximum context length is exceeded".into(),
    ));
    lh_session::machine::Exchange {
        result: Err(error),
        ..failed("ProviderError", 400)
    }
}

#[test]
fn reply_overflow_triggers_one_compaction_and_retries() {
    let mut cfg = compact_config();
    cfg.compact_threshold = Some(100_000);
    cfg.context_tokens = Some(200_000);

    let mut session = Session::resumed(cfg.clone(), history());
    session.prompt("continue");

    let (first, reply_req) = session.request_body();
    assert_eq!(reply_req.purpose, Purpose::Reply);
    send(&mut session, first, failed("ContextLengthExceeded", 400));

    // Default config (`summary_model: None`, `mask_outputs: false`) starts
    // reactive compaction reduced immediately instead of sending a doomed full summary.
    let (summary, summary_req) = session.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    assert!(summary_req.messages.len() <= reply_req.messages.len());
    send(&mut session, summary, answer("checkpoint"));
    assert_eq!(edits(&session), 1);

    let (retry, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, retry, answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);

    // If the retried reply still overflows, no second compaction fires.
    let mut session = Session::resumed(cfg, history());
    session.prompt("continue");
    let (first, _) = session.request_body();
    send(&mut session, first, failed("ContextLengthExceeded", 400));
    let (summary, _) = session.request_body();
    send(&mut session, summary, answer("checkpoint"));
    let (retry, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, retry, failed("ContextLengthExceeded", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(failure_error(&session), Some("ContextLengthExceeded"));
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
}

#[test]
fn reply_overflow_compaction_failure_stops_without_extra_doomed_reply() {
    let mut cfg = compact_config();
    cfg.compact_threshold = Some(100_000);
    cfg.context_tokens = Some(200_000);

    // Summary request fails with a non-overflow error while `self.fits()` is true.
    let mut session = Session::resumed(cfg.clone(), history());
    session.prompt("continue");
    let (first, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, first, failed("ContextLengthExceeded", 400));

    let (summary, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);
    send(&mut session, summary, failed("BadRequest", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(failure_error(&session), Some("ContextTooLarge"));
    assert_eq!(edits(&session), 0);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));

    // Preparation itself fails while `self.fits()` is true.
    let mut bad_prompt = cfg.clone();
    bad_prompt.compact_prompt = Some("   ".into());
    let mut session = Session::resumed(bad_prompt, history());
    session.prompt("continue");
    let (first, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, first, failed("ContextLengthExceeded", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(failure_error(&session), Some("ContextTooLarge"));
    assert_eq!(edits(&session), 0);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));

    // Without a compact threshold, reply overflow fails immediately.
    let mut disabled = cfg;
    disabled.compact_threshold = None;
    let mut session = Session::resumed(disabled, history());
    session.prompt("continue");
    let (first, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, first, failed("ContextLengthExceeded", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(failure_error(&session), Some("ContextLengthExceeded"));
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
}

#[test]
fn reply_overflow_with_provider_error_skips_backoff_and_compacts_immediately() {
    let mut cfg = compact_config();
    cfg.compact_threshold = Some(100_000);
    cfg.context_tokens = Some(200_000);

    let mut session = Session::resumed(cfg, history());
    session.prompt("continue");
    let (first, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);

    send(&mut session, first, provider_overflow());
    let (summary, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);

    send(&mut session, summary, answer("checkpoint"));
    let (retry, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, retry, answer("ok"));
    assert_eq!(outcome(&session), Outcome::Completed);
}

#[test]
fn reply_overflow_after_prior_summary_failure_fails_immediately() {
    let mut cfg = compact_config();
    cfg.context_tokens = Some(200_000);

    let mut session = Session::resumed(cfg, history());
    session.prompt("continue");

    // Proactive compaction fires first and fails; fitting context continues to Reply.
    let (summary, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);
    send(&mut session, summary, failed("BadRequest", 400));

    let (reply, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, reply, failed("ContextLengthExceeded", 400));

    // `summary_failed` is already set, so no second compaction fires.
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(failure_error(&session), Some("ContextLengthExceeded"));
    assert_eq!(edits(&session), 0);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
}

#[test]
fn reply_overflow_summary_overflow_reduces_once_then_recovers_or_stops() {
    let mut cfg = compact_config();
    cfg.compact_threshold = Some(100_000);
    cfg.context_tokens = Some(200_000);
    cfg.compaction.summary_model = Some("summarizer".into());

    // Unreduced summary overflows -> single reduced retry succeeds -> reply succeeds.
    let mut session = Session::resumed(cfg.clone(), history());
    session.prompt("continue");
    let (first, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, first, failed("ContextLengthExceeded", 400));

    let (summary1, req1) = session.request_body();
    assert_eq!(req1.purpose, Purpose::Summary);
    send(&mut session, summary1, provider_overflow());

    let (summary2, req2) = session.request_body();
    assert_eq!(req2.purpose, Purpose::Summary);
    assert!(req2.messages.len() < req1.messages.len());
    send(&mut session, summary2, answer("checkpoint"));

    let (retry, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, retry, answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);

    // Unreduced summary overflows -> reduced retry also overflows -> fails cleanly.
    let mut session = Session::resumed(cfg, history());
    session.prompt("continue");
    let (first, _) = session.request_body();
    send(&mut session, first, failed("ContextLengthExceeded", 400));
    let (summary1, _) = session.request_body();
    send(&mut session, summary1, failed("ContextLengthExceeded", 400));
    let (summary2, _) = session.request_body();
    send(&mut session, summary2, failed("ContextLengthExceeded", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(failure_error(&session), Some("ContextTooLarge"));
    assert_eq!(edits(&session), 0);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
}
