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
        delta: Delta::Text("shown".into()),
    });
    // The summary shows as it is written, and the phase stays compacting.
    assert_eq!(session.phase(), Some(Phase::Compacting));
    assert!(session.has(|effect| matches!(
        effect,
        Effect::Live(lh_session::machine::Live::Delta(Delta::Text(text))) if text == "shown"
    )));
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

    session.feed(Input::Compact { focus: None });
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
fn invalid_summaries_retry_once_then_leave_context_unchanged_and_fitting_context_can_continue() {
    // A single invalid summary (blank or stray tool call) retries once and recovers.
    for invalid in [answer(" "), calls(&[("bad", "echo no")])] {
        let mut session = Session::new(compact_config());
        session.prompt("task");
        let (first, req) = session.request_body();
        assert_eq!(req.purpose, Purpose::Summary);
        send(&mut session, first, invalid);

        let (retry, req) = session.request_body();
        assert_eq!(req.purpose, Purpose::Summary);
        send(&mut session, retry, answer("recovered checkpoint"));
        assert_eq!(edits(&session), 1);
        assert_eq!(session.request_body().1.purpose, Purpose::Reply);
    }

    // Two consecutive invalid summaries stop retrying and fall back to fitting context.
    for make in [|| answer(" "), || calls(&[("bad", "echo no")])] {
        let mut session = Session::new(compact_config());
        session.prompt("task");
        let (first, req) = session.request_body();
        assert_eq!(req.purpose, Purpose::Summary);
        send(&mut session, first, make());

        let (retry, req) = session.request_body();
        assert_eq!(req.purpose, Purpose::Summary);
        send(&mut session, retry, make());

        assert_eq!(edits(&session), 0);
        assert_eq!(session.machine.state().context().len(), 2);
        assert_eq!(session.request_body().1.purpose, Purpose::Reply);
    }

    // A non-transient failed summary exchange does not retry as InvalidSummary.
    let mut session = Session::new(compact_config());
    session.prompt("task");
    session.reply(failed("IncompleteResponse", 200));
    assert_eq!(edits(&session), 0);
    assert_eq!(session.machine.state().context().len(), 2);
    assert_eq!(session.request_body().1.purpose, Purpose::Reply);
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
    session.feed(Input::Compact { focus: None });
    assert!(session.has(
        |effect| matches!(effect, Effect::Refused(error) if error.name() == "NothingToCompact")
    ));
}

#[test]
fn manual_busy_stages_compact_and_stop_clears_without_mutation() {
    let mut session = Session::new(auto());
    session.prompt("task");
    let req = session.request();
    session.effects.clear();
    session.feed(Input::Compact {
        focus: Some("keep errors".into()),
    });
    assert!(!session.has(|effect| matches!(effect, Effect::Refused(_))));
    assert!(session.machine.runtime().pending.compact);
    assert!(session.machine.runtime().can_compact);

    session.feed(Input::Stop);
    assert_eq!(session.phase(), Some(Phase::Stopping));
    assert!(!session.machine.runtime().pending.compact);
    assert!(session.has(|effect| matches!(effect, Effect::Abort { .. })));
    send(&mut session, req, cancelled("reply fragment"));
    assert_eq!(outcome(&session), Outcome::Cancelled);
    assert!(!session.machine.runtime().pending.compact);
    assert_eq!(edits(&session), 0);
    assert_eq!(session.machine.state().context().len(), 3);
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
        focus: Some("x".repeat(PROMPT_LIMIT)),
    });
    assert!(session.has(|effect| {
        matches!(effect, Effect::Refused(error) if error.name() == "SummaryPromptLimit")
    }));
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
    session.feed(Input::Compact { focus: None });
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
    session.feed(Input::Compact { focus: None });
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
fn retry_drops_oversized_partial_output_while_cancelled_text_still_respects_window() {
    let mut cfg = auto();
    cfg.context_tokens = Some(1000);
    let mut session = Session::new(cfg.clone());
    session.prompt("task");
    let mut failure = failed("IncompleteStream", 200);
    failure.content = "partial ".repeat(2000);
    session.reply(failure);
    session.pass(500);
    session.feed(Input::Tick);
    // Output the retry could not carry inside the window gives way to it.
    assert!(session.has(|effect| matches!(effect, Effect::Request { .. })));

    // An explicit cancel keeps shown answer text, so a follow-up prompt cannot
    // exceed the context window.
    let mut cancelled = Session::new(cfg);
    cancelled.prompt("task");
    cancelled.feed(Input::Stop);
    let mut stopped = failed("Cancelled", 200);
    stopped.content = "partial ".repeat(2000);
    cancelled.reply(stopped);
    cancelled.prompt("next");
    assert_eq!(outcome(&cancelled), Outcome::Failed);
    assert!(!cancelled.has(|effect| matches!(effect, Effect::Request { .. })));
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
        session.feed(Input::Compact { focus: None });
    }

    let refusals = session
        .effects
        .iter()
        .filter(|effect| {
            matches!(effect,
                Effect::Refused(error) if error.name() == "NothingToCompact"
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
    session.feed(Input::Compact { focus: None });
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

#[test]
fn deferred_compact_mid_turn_runs_at_next_step_and_latest_focus_wins() {
    let mut session = Session::new(auto());
    session.prompt("run a tool");
    let (first_req, _) = session.request_body();

    // Stage compact twice while the reply is in flight: latest focus wins.
    session.feed(Input::Compact {
        focus: Some("stale focus".into()),
    });
    session.feed(Input::Compact {
        focus: Some("keep tool outputs".into()),
    });
    assert!(session.machine.runtime().pending.compact);
    assert!(session.machine.runtime().can_compact);

    // Reply asks for a tool call; compaction waits until the call finishes.
    send(&mut session, first_req, calls(&[("c1", "ls")]));
    assert!(session.runs("c1"));
    assert!(session.machine.runtime().pending.compact);

    session.effects.clear();
    session.ran("c1", Status::Exited);

    // At the step boundary after the tool finishes, compaction runs with the
    // latest focus, then continues the turn with the compacted context.
    assert!(!session.machine.runtime().pending.compact);
    let (summary_id, summary_req) = session.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    let prompt = summary_req
        .messages
        .last()
        .unwrap()
        .content
        .as_deref()
        .unwrap();
    assert!(prompt.contains("keep tool outputs"), "{prompt}");
    assert!(!prompt.contains("stale focus"), "{prompt}");

    send(&mut session, summary_id, answer("compacted mid-turn"));
    assert_eq!(edits(&session), 1);

    let (reply_id, reply_req) = session.request_body();
    assert_eq!(reply_req.purpose, Purpose::Reply);
    send(&mut session, reply_id, answer("final answer"));
    assert_eq!(outcome(&session), Outcome::Completed);
}

#[test]
fn deferred_compact_on_final_reply_runs_before_completing_and_does_not_leak_checkpoint() {
    let mut session = Session::new(auto());
    session.prompt("answer directly");
    let (req_id, _) = session.request_body();

    session.feed(Input::Compact {
        focus: Some("wrap up".into()),
    });
    assert!(session.machine.runtime().pending.compact);

    // Model answers with no tool calls and no queued prompts: deferred compact
    // runs before closing the turn.
    send(&mut session, req_id, answer("the real answer"));
    assert!(!session.machine.runtime().pending.compact);

    let (summary_id, summary_req) = session.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    send(
        &mut session,
        summary_id,
        answer("internal checkpoint summary"),
    );
    assert_eq!(outcome(&session), Outcome::Completed);
    assert_eq!(edits(&session), 1);
    assert_eq!(
        session.machine.state().last_answer().map(|s| s.as_ref()),
        Some("the real answer")
    );
    assert_eq!(
        session
            .machine
            .state()
            .ended()
            .and_then(|ended| ended.said.as_deref()),
        Some("the real answer")
    );

    // Even with `tail_tokens == 0` (where compaction trims the final reply out
    // of context), `ended.said` and `last_answer` preserve the real answer.
    let mut zero_tail_cfg = auto();
    zero_tail_cfg.compaction.tail_tokens = 0;
    let mut zero_tail = Session::new(zero_tail_cfg);
    zero_tail.prompt("tell me");
    let (reply_id, _) = zero_tail.request_body();
    zero_tail.feed(Input::Compact { focus: None });
    send(&mut zero_tail, reply_id, answer("real final answer"));
    let (summary_id, _) = zero_tail.request_body();
    send(&mut zero_tail, summary_id, answer("trimmed checkpoint"));
    assert_eq!(outcome(&zero_tail), Outcome::Completed);
    assert_eq!(
        zero_tail.machine.state().last_answer().map(|s| s.as_ref()),
        Some("real final answer")
    );
    assert_eq!(
        zero_tail
            .machine
            .state()
            .ended()
            .and_then(|ended| ended.said.as_deref()),
        Some("real final answer")
    );

    // Standalone manual compaction also never leaks the checkpoint into ended.said or last_answer.
    let mut standalone = Session::resumed(auto(), history());
    standalone.feed(Input::Compact { focus: None });
    standalone.reply(answer("checkpoint only"));
    assert_eq!(outcome(&standalone), Outcome::Completed);
    assert_eq!(standalone.machine.state().last_answer(), None);
    assert_eq!(
        standalone
            .machine
            .state()
            .ended()
            .and_then(|ended| ended.said.as_deref()),
        None
    );
}

#[test]
fn compact_runs_immediately_in_reply_backoff_and_rest() {
    use lh_core::record::InputOrigin;

    // 1. In reply backoff, compact runs immediately and continues the turn.
    let mut session = Session::new(auto());
    session.prompt("retry me");
    session.reply(failed("HttpStatus", 503));
    assert_eq!(session.phase(), Some(Phase::Retrying));
    assert!(session.machine.runtime().can_compact);

    session.effects.clear();
    session.feed(Input::Compact {
        focus: Some("from backoff".into()),
    });
    assert!(!session.machine.runtime().pending.compact);
    let (summary_id, summary_req) = session.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    send(&mut session, summary_id, answer("summary"));

    let (reply_id, reply_req) = session.request_body();
    assert_eq!(reply_req.purpose, Purpose::Reply);
    send(&mut session, reply_id, answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);

    // 2. In Stage::Rest, compact runs immediately and returns to Stage::Rest
    //    if no prompt arrived, or continues if a child reported meanwhile.
    let mut log = opening();
    log.push(Record::Child {
        name: "worker".into(),
        profile: "coder".into(),
        dispatch: None,
    });
    let mut resting = Session::resumed(auto(), log);
    resting.prompt("delegate");
    resting.reply(answer("waiting on worker"));
    let _first_rest = resting.rest();
    assert!(resting.machine.runtime().can_compact);

    resting.effects.clear();
    resting.feed(Input::Compact { focus: None });
    let (summary_id, summary_req) = resting.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    send(&mut resting, summary_id, answer("rest summary"));

    // Still waiting for children -> enters a fresh Rest.
    let second_rest = resting.rest();
    assert_eq!(resting.phase(), Some(Phase::Agents));

    // A second compact right after compaction has no new work -> NothingToCompact.
    assert!(!resting.machine.runtime().can_compact);
    resting.effects.clear();
    resting.feed(Input::Compact { focus: None });
    assert!(resting.has(
        |effect| matches!(effect, Effect::Refused(error) if error.name() == "NothingToCompact")
    ));

    // Child reports -> turn continues, then completes on Rested.
    resting.feed(Input::Prompt {
        own: None,
        attended: false,
        client: "0000000000000001".into(),
        key: second_rest,
        text: "worker: finished".into(),
        files: Vec::new(),
        origin: InputOrigin::Children,
        grant: None,
    });
    let (reply_id, reply_req) = resting.request_body();
    assert_eq!(reply_req.purpose, Purpose::Reply);
    send(&mut resting, reply_id, answer("all done"));
    let final_rest = resting.rest();
    resting.feed(Input::Rested { key: final_rest });
    assert_eq!(outcome(&resting), Outcome::Completed);
}

#[test]
fn overflow_forced_compaction_keeps_shown_output_for_the_summary() {
    use lh_session::machine::{Exchange, Live};

    let mut cfg = compact_config();
    cfg.compact_threshold = Some(100_000);
    cfg.context_tokens = Some(200_000);

    let mut session = Session::resumed(cfg, history());
    session.prompt("continue");

    let (first, _) = session.request_body();
    session.feed(Input::Delta {
        request: first,
        delta: Delta::Reasoning("partial reasoning".into()),
    });
    session.feed(Input::Delta {
        request: first,
        delta: Delta::Text("partial text".into()),
    });

    session.effects.clear();
    send(
        &mut session,
        first,
        Exchange {
            content: "partial text".into(),
            reasoning: "partial reasoning".into(),
            ..failed("ContextLengthExceeded", 400)
        },
    );

    // The shown output becomes the reply's record, which ends the live
    // stream, so nothing is dropped and the summary reads it.
    assert!(!session.has(|effect| matches!(effect, Effect::Live(Live::Dropped))));
    let kept = session.log.iter().rev().find_map(|record| match record {
        Record::Message { message, .. } if message.role == Role::Assistant => Some(message),
        _ => None,
    });
    let kept = kept.expect("the shown output is kept");
    assert_eq!(kept.content.as_deref(), Some("partial text"));
    assert_eq!(kept.reasoning.as_deref(), Some("partial reasoning"));
    let (_, summary_req) = session.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
}

#[test]
fn manual_compact_refuses_during_summary_stop_warm_without_work_and_oversized_focus() {
    // Oversized focus mid-turn is refused up front without failing the active turn.
    let mut session = Session::new(auto());
    session.prompt("work");
    let (reply_id, _) = session.request_body();
    session.effects.clear();
    session.feed(Input::Compact {
        focus: Some("x".repeat(lh_core::conversation::PROMPT_LIMIT + 1)),
    });
    assert!(session.has(|effect| {
        matches!(effect, Effect::Refused(error) if error.name() == "SummaryPromptLimit")
    }));
    assert!(!session.machine.runtime().pending.compact);
    send(&mut session, reply_id, answer("still ok"));
    assert_eq!(outcome(&session), Outcome::Completed);

    // During an active Summary request, another /compact is refused and not staged.
    let mut summarizing = Session::resumed(auto(), history());
    summarizing.feed(Input::Compact { focus: None });
    let (summary_id, summary_req) = summarizing.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    assert!(!summarizing.machine.runtime().can_compact);
    summarizing.effects.clear();
    summarizing.feed(Input::Compact {
        focus: Some("again".into()),
    });
    assert!(summarizing.has(|effect| {
        matches!(effect, Effect::Refused(error) if error.name() == "NothingToCompact")
    }));
    assert!(!summarizing.machine.runtime().pending.compact);
    send(&mut summarizing, summary_id, answer("checkpoint"));
    assert_eq!(outcome(&summarizing), Outcome::Completed);

    // While stopping a turn, /compact is refused and cannot stage.
    let mut stopping = Session::new(auto());
    stopping.prompt("work");
    let (reply_id, _) = stopping.request_body();
    stopping.feed(Input::Stop);
    assert!(!stopping.machine.runtime().can_compact);
    stopping.effects.clear();
    stopping.feed(Input::Compact { focus: None });
    assert!(stopping.has(|effect| {
        matches!(effect, Effect::Refused(error) if error.name() == "NothingToCompact")
    }));
    assert!(!stopping.machine.runtime().pending.compact);
    send(&mut stopping, reply_id, answer("cancelled"));

    // During Warm with no new work (right after compaction), /compact is refused.
    let mut warmed = Session::resumed(auto(), history());
    warmed.feed(Input::Compact { focus: None });
    let (summary_id, _) = warmed.request_body();
    send(&mut warmed, summary_id, answer("checkpoint"));
    assert_eq!(outcome(&warmed), Outcome::Completed);
    warmed.feed(Input::Warm);
    let (_, warm_req) = warmed.request_body();
    assert_eq!(warm_req.purpose, Purpose::Warm);
    assert!(!warmed.machine.runtime().can_compact);
    warmed.effects.clear();
    warmed.feed(Input::Compact { focus: None });
    assert!(warmed.has(|effect| {
        matches!(effect, Effect::Refused(error) if error.name() == "NothingToCompact")
    }));
    assert!(!warmed.machine.runtime().pending.compact);
}

#[test]
fn start_compact_clears_pending_compact_on_backoff_and_overflow() {
    // 1. Staged compact during Reply is cleared when another compact runs in Backoff.
    let mut session = Session::resumed(auto(), history());
    session.prompt("work");
    let (reply_id, _) = session.request_body();
    session.feed(Input::Compact {
        focus: Some("focus-1".into()),
    });
    assert!(session.machine.runtime().pending.compact);

    send(&mut session, reply_id, failed("HttpStatus", 503));
    assert_eq!(session.phase(), Some(Phase::Retrying));

    session.effects.clear();
    session.feed(Input::Compact {
        focus: Some("focus-2".into()),
    });
    assert!(!session.machine.runtime().pending.compact);
    let (summary_id, summary_req) = session.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    // Even if a prompt queues while summary runs, no second spurious compaction fires.
    session.prompt("follow up");
    session.effects.clear();
    send(&mut session, summary_id, answer("summary-2"));
    let (next_reply, next_req) = session.request_body();
    assert_eq!(next_req.purpose, Purpose::Reply);
    send(&mut session, next_reply, answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);

    // 2. Staged compact during Reply is cleared when forced overflow compaction starts.
    let mut cfg = compact_config();
    cfg.compact_threshold = Some(100_000);
    cfg.context_tokens = Some(200_000);
    let mut overflow = Session::resumed(cfg, history());
    overflow.prompt("continue");
    let (first, _) = overflow.request_body();
    overflow.feed(Input::Compact {
        focus: Some("stale".into()),
    });
    assert!(overflow.machine.runtime().pending.compact);

    overflow.effects.clear();
    send(&mut overflow, first, failed("ContextLengthExceeded", 400));
    assert!(!overflow.machine.runtime().pending.compact);
    let (summary_id, summary_req) = overflow.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    overflow.prompt("queued during overflow");
    overflow.effects.clear();
    send(&mut overflow, summary_id, answer("forced summary"));
    let (next_reply, next_req) = overflow.request_body();
    assert_eq!(next_req.purpose, Purpose::Reply);
    send(&mut overflow, next_reply, answer("ok"));
    assert_eq!(outcome(&overflow), Outcome::Completed);
}

#[test]
fn compact_and_deferred_profile_switch_validate_summary_prompt_limit_in_both_orders() {
    use lh_session::machine::settings::SettingsChange;

    let long_prompt = "p".repeat(lh_core::conversation::PROMPT_LIMIT - 10);
    let switch_to_long = |frame| {
        let mut cfg = auto();
        cfg.compact_prompt = Some(long_prompt.clone());
        let profile = cfg.grant.own().profile.clone();
        Input::Settings {
            change: Box::new(SettingsChange {
                profile: Some(profile),
                frame: Some(frame),
                config: Some(cfg),
                ..SettingsChange::default()
            }),
        }
    };

    // Order A: stage profile switch first, then /compact with focus pushing past limit.
    let mut a = Session::new(auto());
    a.prompt("work");
    let (reply_id, _) = a.request_body();
    let frame = a.machine.state().frame().unwrap().clone();
    a.feed(switch_to_long(frame));
    a.effects.clear();
    a.feed(Input::Compact {
        focus: Some("too much focus".into()),
    });
    assert!(a.has(|effect| {
        matches!(effect, Effect::Refused(error) if error.name() == "SummaryPromptLimit")
    }));
    assert!(!a.machine.runtime().pending.compact);
    send(&mut a, reply_id, answer("still ok"));
    assert_eq!(outcome(&a), Outcome::Completed);

    // Order B: stage /compact first, then profile switch whose compact_prompt overflows limit.
    let mut b = Session::new(auto());
    b.prompt("work");
    let (reply_id, _) = b.request_body();
    b.feed(Input::Compact {
        focus: Some("some focus".into()),
    });
    assert!(b.machine.runtime().pending.compact);
    b.effects.clear();
    let frame = b.machine.state().frame().unwrap().clone();
    b.feed(switch_to_long(frame));
    assert!(b.has(|effect| {
        matches!(effect, Effect::Refused(error) if error.name() == "SummaryPromptLimit")
    }));
    send(&mut b, reply_id, answer("still ok"));
    let (summary_id, summary_req) = b.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    send(&mut b, summary_id, answer("checkpoint"));
    assert_eq!(outcome(&b), Outcome::Completed);
}

#[test]
fn deferred_compact_fires_on_backoff_retry_in_rest_and_continues_on_mid_rest_report() {
    use lh_core::record::InputOrigin;

    // 1. Deferred compact staged during Reply fires when Reply backoff expires in retry().
    let mut retrying = Session::resumed(auto(), history());
    retrying.prompt("work");
    let (reply_id, _) = retrying.request_body();
    retrying.feed(Input::Compact {
        focus: Some("on retry".into()),
    });
    send(&mut retrying, reply_id, failed("HttpStatus", 503));
    assert_eq!(retrying.phase(), Some(Phase::Retrying));
    assert!(retrying.machine.deadline().is_some());
    retrying.pass(500);
    retrying.effects.clear();
    retrying.feed(Input::Tick);
    let (summary_id, summary_req) = retrying.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    send(&mut retrying, summary_id, answer("checkpoint"));
    let (next_reply, next_req) = retrying.request_body();
    assert_eq!(next_req.purpose, Purpose::Reply);
    send(&mut retrying, next_reply, answer("done"));
    assert_eq!(outcome(&retrying), Outcome::Completed);

    // 2. Post-compaction Backoff(Reply) starts with !has_new_work(), refuses
    //    manual compact until a prompt is queued, then delivers and compacts.
    let mut post = Session::resumed(compact_config(), history());
    post.prompt("trigger auto compact");
    let (auto_summary, auto_req) = post.request_body();
    assert_eq!(auto_req.purpose, Purpose::Summary);
    send(&mut post, auto_summary, answer("auto checkpoint"));
    // Post-compaction reply now has !has_new_work().
    let (post_reply, post_req) = post.request_body();
    assert_eq!(post_req.purpose, Purpose::Reply);
    send(&mut post, post_reply, failed("HttpStatus", 503));
    assert!(!post.machine.runtime().can_compact);

    // Queueing a prompt makes Backoff(Reply) compactable and executes Summary immediately.
    post.prompt("queued while retrying");
    assert!(post.machine.runtime().can_compact);
    post.effects.clear();
    post.feed(Input::Compact {
        focus: Some("include queued".into()),
    });
    let (queued_summary, queued_req) = post.request_body();
    assert_eq!(queued_req.purpose, Purpose::Summary);
    send(&mut post, queued_summary, answer("post-queue checkpoint"));
    let (final_reply, final_req) = post.request_body();
    assert_eq!(final_req.purpose, Purpose::Reply);
    send(&mut post, final_reply, answer("done after queue compact"));
    assert_eq!(outcome(&post), Outcome::Completed);

    // 2b. Staged compact during a post-compaction Request(Reply) (where
    //     has_new_work() is false) must survive a transient 503 retry and run
    //     once the retried reply produces new work.
    let mut staged = Session::resumed(compact_config(), history());
    staged.prompt("trigger auto compact");
    let (auto_summary, auto_req) = staged.request_body();
    assert_eq!(auto_req.purpose, Purpose::Summary);
    send(&mut staged, auto_summary, answer("auto checkpoint"));
    let (post_reply, post_req) = staged.request_body();
    assert_eq!(post_req.purpose, Purpose::Reply);
    staged.feed(Input::Compact {
        focus: Some("keep after retry".into()),
    });
    assert!(staged.machine.runtime().pending.compact);

    send(&mut staged, post_reply, failed("HttpStatus", 503));
    staged.pass(500);
    staged.effects.clear();
    staged.feed(Input::Tick);
    let (retried_reply, retried_req) = staged.request_body();
    assert_eq!(retried_req.purpose, Purpose::Reply);
    assert!(
        staged.machine.runtime().pending.compact,
        "retry() with !has_new_work() must preserve pending_compact"
    );
    // Retried reply produces a tool call (new work); after tool finishes,
    // step() fires the staged Summary.
    send(&mut staged, retried_reply, calls(&[("c1", "ls")]));
    assert!(staged.runs("c1"));
    staged.effects.clear();
    staged.ran("c1", Status::Exited);
    let (staged_summary, staged_req) = staged.request_body();
    assert_eq!(staged_req.purpose, Purpose::Summary);
    send(&mut staged, staged_summary, answer("kept checkpoint"));
    let (done_reply, _) = staged.request_body();
    send(&mut staged, done_reply, answer("all done"));
    assert_eq!(outcome(&staged), Outcome::Completed);

    // 3. Deferred compact staged mid-turn fires when entering Rest, and a child
    //    report arriving while the AfterCompact::Rest summary is in flight
    //    continues directly into step().
    let mut log = opening();
    log.push(Record::Child {
        name: "worker".into(),
        profile: "coder".into(),
        dispatch: None,
    });
    let mut resting = Session::resumed(auto(), log);
    resting.prompt("delegate");
    let (reply_id, _) = resting.request_body();
    resting.feed(Input::Compact { focus: None });
    resting.effects.clear();
    send(&mut resting, reply_id, answer("waiting on worker"));
    let (summary_id, summary_req) = resting.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);

    // Child report arrives while AfterCompact::Rest summary is still in flight.
    resting.feed(Input::Prompt {
        own: None,
        attended: false,
        client: "0000000000000001".into(),
        key: 99,
        text: "worker: ready".into(),
        files: Vec::new(),
        origin: InputOrigin::Children,
        grant: None,
    });
    resting.effects.clear();
    send(&mut resting, summary_id, answer("rest summary"));
    let (final_reply, final_req) = resting.request_body();
    assert_eq!(final_req.purpose, Purpose::Reply);
    send(&mut resting, final_reply, answer("finished"));
    let final_rest = resting.rest();
    resting.feed(Input::Rested { key: final_rest });
    assert_eq!(outcome(&resting), Outcome::Completed);
}

#[test]
fn continue_waking_backoff_settles_settings_delivers_queue_and_runs_staged_compact() {
    use lh_session::machine::settings::SettingsChange;

    let mut session = Session::resumed(auto(), history());
    session.prompt("first");
    let (reply_id, _) = session.request_body();

    // Stage settings (effort), a queued prompt, and manual compact while Reply is in flight.
    session.feed(Input::Settings {
        change: Box::new(SettingsChange {
            effort: Some(Some(lh_core::model::Effort::High)),
            ..SettingsChange::default()
        }),
    });
    session.prompt("queued before retry");
    session.feed(Input::Compact {
        focus: Some("keep continue focus".into()),
    });
    assert!(session.machine.runtime().pending.compact);

    // Non-Retry-After transient 503 enters Stage::Backoff(Reply).
    send(&mut session, reply_id, failed("HttpStatus", 503));
    assert!(session.machine.deadline().is_some());

    // Input::Continue wakes Backoff(Reply) through retry(): settles effort,
    // delivers queued prompt, and starts Purpose::Summary before the retried Reply.
    session.effects.clear();
    session.feed(Input::Continue { attended: true });
    assert_eq!(
        session.machine.state().glance().effort,
        Some(lh_core::model::Effort::High)
    );
    assert!(!session.machine.runtime().pending.compact);
    let (summary_id, summary_req) = session.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    let summary_text = summary_req
        .messages
        .last()
        .and_then(|msg| msg.content.as_deref())
        .unwrap_or_default();
    assert!(
        summary_text.contains("keep continue focus"),
        "{summary_text}"
    );
    assert!(
        summary_req
            .messages
            .iter()
            .any(|msg| msg.content.as_deref() == Some("queued before retry")),
        "queued prompt must be delivered before summary"
    );

    send(&mut session, summary_id, answer("continued checkpoint"));
    let (next_reply, next_req) = session.request_body();
    assert_eq!(next_req.purpose, Purpose::Reply);
    send(&mut session, next_reply, answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
}

#[test]
fn forced_overflow_compaction_uses_active_config_not_unsettled_profile_prompt() {
    use lh_session::machine::settings::SettingsChange;

    let mut active = compact_config();
    active.compact_threshold = Some(1_000_000);
    active.compact_prompt = Some("ACTIVE_PROMPT_MARKER".into());

    let mut staged_profile = active.clone();
    staged_profile.compact_prompt = Some("STAGED_PROMPT_MARKER".into());

    let mut session = Session::resumed(active, history());
    session.prompt("continue");
    let (reply_id, _) = session.request_body();
    let frame = session.machine.state().frame().unwrap().clone();

    // Stage a profile switch with a distinct compact_prompt while Reply is in flight.
    let profile_name = staged_profile.grant.own().profile.clone();
    session.feed(Input::Settings {
        change: Box::new(SettingsChange {
            profile: Some(profile_name.clone()),
            frame: Some(frame),
            config: Some(staged_profile),
            ..SettingsChange::default()
        }),
    });
    assert_eq!(
        session.machine.runtime().pending.profile.as_deref(),
        Some(profile_name.as_str())
    );

    // ContextTooLarge triggers forced overflow compaction without settling the profile switch;
    // prepare_compact must use the active profile's compact_prompt, not the unsettled one.
    session.effects.clear();
    send(&mut session, reply_id, failed("ContextTooLarge", 400));
    let (summary_id, summary_req) = session.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    let instruction = summary_req
        .messages
        .last()
        .and_then(|msg| msg.content.as_deref())
        .unwrap_or_default();
    assert!(
        instruction.contains("ACTIVE_PROMPT_MARKER"),
        "{instruction}"
    );
    assert!(
        !instruction.contains("STAGED_PROMPT_MARKER"),
        "{instruction}"
    );

    send(&mut session, summary_id, answer("overflow summary"));
    let (next_reply, _) = session.request_body();
    send(&mut session, next_reply, answer("recovered"));
    assert_eq!(outcome(&session), Outcome::Completed);
}
