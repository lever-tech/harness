//! Going on with a turn that did not end well, with no new prompt.
use super::common::*;
use lh_core::{
    compaction::Policy, conversation::Status, model::Wire, record::Purpose, status::Phase,
};
use lh_session::{
    fold::State,
    machine::{Config, Delta, Effect, Input},
    record::{Outcome, Record},
};

fn go_on(session: &mut Session) {
    session.effects.clear();
    session.feed(Input::Continue { attended: false });
}

/// What the request that is out sends, message by message.
fn sent(session: &Session) -> Vec<String> {
    let request = session.effects.iter().find_map(|effect| match effect {
        Effect::Request { request, .. } => Some(request),
        _ => None,
    });
    let messages = request.expect("a request is out").messages.iter();

    texts(messages.map(|message| &**message))
}

fn refusal(session: &mut Session) -> Option<&'static str> {
    session.effects.iter().find_map(|effect| match effect {
        Effect::Refused(error) => Some(error.name()),
        _ => None,
    })
}

fn inputs(session: &Session) -> usize {
    let input = |record: &&Record| matches!(record, Record::Input(_));

    session.log.iter().filter(input).count()
}

/// A session on the wire that takes a last assistant message for words put
/// in the model's mouth.
fn anthropic() -> Session {
    let mut log = opening();

    if let Record::Frame(frame) = &mut log[1] {
        frame.wire = Wire::AnthropicMessages;
    }

    Session::resumed(auto(), log)
}

/// Stops a reply that has shown `shown`.
fn stop_at(session: &mut Session, shown: &str) {
    let request = session.request();

    session.feed(Input::Delta {
        request,
        delta: Delta::Text(shown.into()),
    });
    session.feed(Input::Stop);
    session.feed(Input::Replied {
        request,
        exchange: Box::new(cancelled(shown)),
    });

    assert_eq!(outcome(session), Outcome::Cancelled);
}

#[test]
fn a_failed_turn_goes_on_with_the_context_it_had_and_no_new_message() {
    let mut session = Session::new(auto());

    session.prompt("p");
    session.reply(failed("HttpStatus", 400));
    assert_eq!(outcome(&session), Outcome::Failed);

    go_on(&mut session);

    assert_eq!(sent(&session), ["p"]);
    assert_eq!(inputs(&session), 1);

    session.reply(answer("a"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn a_stopped_reply_goes_on_from_what_it_showed() {
    let mut session = Session::new(auto());

    session.prompt("p");
    stop_at(&mut session, "Once");
    go_on(&mut session);

    assert_eq!(sent(&session), ["p", "Once"]);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn a_wire_that_would_take_broken_text_for_a_prefill_has_it_taken_out() {
    let mut session = anthropic();

    session.prompt("p");
    stop_at(&mut session, "Once");
    let records = session.log.len();

    go_on(&mut session);

    assert!(matches!(session.log[records], Record::Rewind { .. }));
    assert_eq!(sent(&session), ["p"]);

    session.reply(answer("a"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn calls_a_stop_cut_short_stay_as_their_results_say() {
    let mut session = Session::new(auto());

    session.prompt("p");
    session.reply(calls(&[("c1", "sleep 9"), ("c2", "ls")]));
    session.feed(Input::Stop);
    session.ran("c1", Status::Cancelled);
    assert_eq!(outcome(&session), Outcome::Cancelled);

    go_on(&mut session);

    // The prompt, the reply that called, and both results.
    assert_eq!(sent(&session).len(), 4);
    assert!(!session.runs("c1") && !session.runs("c2"));
}

#[test]
fn a_turn_a_restart_cut_goes_on() {
    let mut whole = Session::new(auto());

    whole.prompt("p");
    whole.reply(calls(&[("c1", "ls")]));

    let mut session = Session::resumed(auto(), whole.log.clone());
    let effects = session.machine.recover(session.now());
    session.take(effects);
    assert_eq!(outcome(&session), Outcome::Failed);

    go_on(&mut session);

    assert_eq!(sent(&session).len(), 3);
}

#[test]
fn a_rewind_to_a_prompt_and_going_on_asks_for_the_answer_again() {
    let mut session = Session::new(auto());

    session.prompt("one");
    session.reply(answer("first"));
    session.prompt("two");
    session.reply(answer("second"));

    let two = session.log.iter().position(|record| {
        matches!(record, Record::Message { message, .. } if message.content.as_deref() == Some("two"))
    });
    session.feed(Input::Rewind {
        to: two.unwrap() as u64,
    });
    go_on(&mut session);

    assert_eq!(sent(&session), ["one", "first", "two"]);
}

#[test]
fn nothing_goes_on_after_an_answer_or_during_a_turn_and_nothing_is_written() {
    // Nothing was ever asked.
    let mut session = Session::new(auto());
    let records = session.log.len();
    go_on(&mut session);
    assert_eq!(refusal(&mut session), Some("NothingToContinue"));
    assert_eq!(session.log.len(), records);

    // A turn runs.
    session.prompt("p");
    let request = session.request();
    let records = session.log.len();
    go_on(&mut session);
    assert_eq!(refusal(&mut session), Some("SessionBusy"));
    assert_eq!(session.log.len(), records);

    // The model ended its answer.
    session.feed(Input::Replied {
        request,
        exchange: Box::new(answer("a")),
    });
    let records = session.log.len();
    go_on(&mut session);
    assert_eq!(refusal(&mut session), Some("NothingToContinue"));
    assert_eq!(session.log.len(), records);
}

#[test]
fn continuing_during_non_retry_after_backoff_wakes_immediately() {
    let mut session = Session::new(auto());

    session.prompt("p");
    session.reply(failed("ConnectLimit", 0));
    assert!(session.machine.deadline().is_some());
    let before = session.machine.status(session.now().at).unwrap();
    assert_eq!(before.phase, Phase::Retrying);
    assert_eq!(before.retry.unwrap().attempt, 2);

    go_on(&mut session);

    assert!(session.machine.deadline().is_none());
    assert_eq!(refusal(&mut session), None);
    let after = session.machine.status(session.now().at).unwrap();
    assert_eq!(after.phase, Phase::Requested);
    assert!(after.retry.is_none());
    let (id, request) = session.request_body();
    assert_eq!(request.attempt, 2);
    assert_eq!(
        texts(request.messages.iter().map(|message| &**message)),
        ["p"]
    );

    // A late tick after waking does not send a duplicate request.
    session.feed(Input::Tick);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));

    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("a")),
    });
    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn waking_backoff_preserves_retry_progression_on_repeat_failure() {
    let mut session = Session::new(auto());

    session.prompt("p");
    session.reply(failed("ConnectLimit", 0));
    assert_eq!(
        session.machine.deadline().unwrap().since(session.now().at),
        500
    );

    go_on(&mut session);
    let (id, request) = session.request_body();
    assert_eq!(request.attempt, 2);

    // Failing again advances backoff to the doubled wait and attempt 3.
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(failed("ConnectLimit", 0)),
    });
    assert_eq!(
        session.machine.deadline().unwrap().since(session.now().at),
        1_000
    );
    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.phase, Phase::Retrying);
    assert_eq!(status.retry.unwrap().attempt, 3);

    go_on(&mut session);
    let (id, request) = session.request_body();
    assert_eq!(request.attempt, 3);

    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("a")),
    });
    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn continuing_during_compaction_backoff_wakes_summary_immediately() {
    let compact = Config {
        compact_threshold: Some(1),
        compaction: Policy {
            tail_tokens: 0,
            ..Policy::default()
        },
        ..auto()
    };
    let mut session = Session::new(compact);

    session.prompt("task");
    session.reply(failed("HttpStatus", 503));
    assert!(session.machine.deadline().is_some());
    let before = session.machine.status(session.now().at).unwrap();
    assert_eq!(before.phase, Phase::Retrying);
    assert_eq!(before.retry.unwrap().attempt, 2);

    go_on(&mut session);

    assert!(session.machine.deadline().is_none());
    assert_eq!(refusal(&mut session), None);
    let after = session.machine.status(session.now().at).unwrap();
    assert_eq!(after.phase, Phase::Compacting);
    assert!(after.retry.is_none());
    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Summary);
    assert_eq!(request.attempt, 2);

    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("summary")),
    });
    session.reply(answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn continuing_with_attended_during_backoff_promotes_grant() {
    let mut cfg = auto();
    cfg.grant.tree.attended = false;
    let mut session = Session::new(cfg);
    assert!(!session.machine.state().grant().unwrap().tree.attended);

    session.prompt("p");
    session.reply(failed("ConnectLimit", 0));
    assert!(session.machine.deadline().is_some());

    session.effects.clear();
    session.feed(Input::Continue { attended: true });

    assert!(session.machine.state().grant().unwrap().tree.attended);
    assert!(session.machine.deadline().is_none());
    let (id, request) = session.request_body();
    assert_eq!(request.attempt, 2);

    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("a")),
    });
    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn continuing_during_retry_after_zero_wakes_immediately() {
    let mut session = Session::new(auto());

    session.prompt("p");
    let mut exchange = failed("HttpStatus", 429);
    exchange.retry_after_ms = Some(0);
    session.reply(exchange);
    assert!(session.machine.deadline().is_some());

    go_on(&mut session);

    assert!(session.machine.deadline().is_none());
    assert_eq!(refusal(&mut session), None);
    let (id, request) = session.request_body();
    assert_eq!(request.attempt, 2);

    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer("a")),
    });
    assert_eq!(outcome(&session), Outcome::Completed);
}

#[test]
fn continuing_during_retry_after_backoff_still_refuses_with_session_busy() {
    let mut session = Session::new(auto());

    session.prompt("p");
    let mut exchange = failed("HttpStatus", 429);
    exchange.retry_after_ms = Some(15_000);
    session.reply(exchange);
    assert!(session.machine.deadline().is_some());

    go_on(&mut session);

    assert_eq!(refusal(&mut session), Some("SessionBusy"));
    assert!(session.machine.deadline().is_some());
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
}

#[test]
fn runtime_can_continue_reflects_failed_compact_rewind_and_approval_required() {
    let mut session = Session::new(auto());

    session.prompt("one");
    session.reply(answer("first"));
    assert!(!session.machine.runtime().can_continue);
    assert!(session.machine.runtime().can_compact);

    // A failed manual compaction leaves an unbroken assistant answer at the
    // tail, so there is nothing to continue even though the last outcome was
    // Failed.
    session.feed(Input::Compact { focus: None });
    session.reply(failed("HttpStatus", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert!(!session.machine.runtime().can_continue);
    assert!(session.machine.runtime().can_compact);

    // Rewinding back to a user prompt makes the context resumable even though
    // no failed turn followed it.
    let prompt_seq = session
        .log
        .iter()
        .position(|record| {
            matches!(record, Record::Message { message, .. } if message.content.as_deref() == Some("one"))
        })
        .unwrap() as u64;
    session.feed(Input::Rewind { to: prompt_seq });
    assert!(session.machine.runtime().can_continue);

    // Continuing into an unattended approval-required turn leaves tool results
    // waiting for the model, so the user can continue after granting approval.
    let mut unattended = auto();
    unattended.grant.tree.attended = false;
    unattended.grant.tree.auto = false;
    let mut gated = Session::new(unattended);
    gated.prompt("run something");
    gated.reply(calls(&[("c1", "rm -rf /tmp/x")]));
    assert_eq!(outcome(&gated), Outcome::ApprovalRequired);
    assert!(gated.machine.runtime().can_continue);
}
