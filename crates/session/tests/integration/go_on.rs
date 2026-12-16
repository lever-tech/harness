//! Going on with a turn that did not end well, with no new prompt.
use super::common::*;
use lh_core::{
    compaction::Policy,
    conversation::{Prompt, Status},
    model::Wire,
    record::Purpose,
    status::Phase,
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

/// Whether the request that is out ends with the harness note that asks the
/// model to go on from a reply it did not finish.
fn ends_continued(session: &Session) -> bool {
    let request = session.effects.iter().find_map(|effect| match effect {
        Effect::Request { request, .. } => Some(request),
        _ => None,
    });
    let last = request.expect("a request is out").messages.last();
    let last = last.expect("the request says something");

    last.prompt == Some(Prompt::Note)
        && (last.content.as_deref())
            .is_some_and(|text| text.contains("stopped before it was complete"))
}

fn rewound(session: &Session) -> bool {
    let rewind = |record: &Record| matches!(record, Record::Rewind { .. });

    session.log.iter().any(rewind)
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

/// A Chat Completions session targeting Google Gemini, which refuses requests
/// ending with a model turn.
fn gemini() -> Session {
    let mut log = opening();

    if let Record::Frame(frame) = &mut log[1] {
        frame.endpoint =
            "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into();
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
fn a_stopped_reply_is_gone_on_from_with_a_note_for_every_wire() {
    for mut session in [Session::new(auto()), anthropic(), gemini()] {
        session.prompt("p");
        stop_at(&mut session, "Once");

        go_on(&mut session);

        // What the model said stays, and the note after it asks for the
        // rest: no request ends with words the model did not finish.
        assert!(!rewound(&session));
        assert_eq!(sent(&session), ["p", "Once"]);
        assert!(ends_continued(&session));

        session.reply(answer("a"));
        assert_eq!(outcome(&session), Outcome::Completed);
        assert!(State::replay(&session.log).is_ok());
    }
}

#[test]
fn a_prompt_after_a_stopped_reply_follows_it_with_no_note() {
    let mut session = Session::new(auto());

    session.prompt("p");
    stop_at(&mut session, "Once");
    session.effects.clear();
    session.prompt("next");

    assert_eq!(sent(&session), ["p", "Once", "next"]);
    assert!(!ends_continued(&session));
}

#[test]
fn gemini_go_on_builds_on_a_broken_reasoning_only_assistant_turn() {
    use lh_core::{
        conversation::{Message, Role},
        record::{Attempt, Failure, Purpose},
        status::Timing,
    };
    use lh_session::record::Done;

    let mut session = gemini();
    session.prompt("p");

    // A failed attempt kept a reasoning-only partial reply, and the turn
    // then failed with 400.
    let mut log = session.log.clone();
    log.push(Record::Attempt(Attempt {
        purpose: Purpose::Reply,
        attempt: 1,
        http_status: 200,
        error: Some("RequestTimeout".into()),
        body_sha256: "0123456789abcdef".into(),
        ..Attempt::default()
    }));
    let mut broken = Message::text(Role::Assistant, String::new());
    broken.reasoning = Some("half thought".into());
    log.push(Record::Message {
        message: Box::new(broken),
        input: None,
        completions: Vec::new(),
    });
    log.push(Record::Attempt(Attempt {
        purpose: Purpose::Reply,
        attempt: 2,
        http_status: 400,
        error: Some("HttpStatus".into()),
        body_sha256: "0123456789abcdef".into(),
        ..Attempt::default()
    }));
    log.push(Record::Done(Done {
        turn: 1,
        outcome: Outcome::Failed,
        failure: Some(Failure {
            error: Some("HttpStatus".into()),
            detail: None,
            at: None,
        }),
        timing: Timing::default(),
    }));

    let mut resumed = Session::resumed(auto(), log);

    go_on(&mut resumed);

    // The partial reply is kept; the wire leaves out a turn that has nothing
    // this server reads rather than send an empty one.
    assert!(!rewound(&resumed));
    assert_eq!(sent(&resumed), ["p", ""]);
    assert!(ends_continued(&resumed));

    resumed.reply(answer("recovered"));
    assert_eq!(outcome(&resumed), Outcome::Completed);
    assert!(State::replay(&resumed.log).is_ok());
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
fn continuing_during_a_backoff_without_retry_after_wakes_the_request_now() {
    let compact = Config {
        compact_threshold: Some(1),
        compaction: Policy {
            tail_tokens: 0,
            ..Policy::default()
        },
        ..auto()
    };
    let mut unattended = auto();
    unattended.grant.tree.attended = false;
    let mut zero = failed("HttpStatus", 429);
    zero.retry_after_ms = Some(0);
    let connect = || failed("ConnectLimit", 0);
    for (config, failure, phase) in [
        (auto(), connect(), Phase::Requested),
        (compact, failed("HttpStatus", 503), Phase::Compacting),
        (unattended, connect(), Phase::Requested),
        (auto(), zero, Phase::Requested),
    ] {
        let attended = !config.grant.tree.attended;
        let purpose = match phase {
            Phase::Compacting => Purpose::Summary,
            _ => Purpose::Reply,
        };
        let mut session = Session::new(config);

        session.prompt("p");
        session.reply(failure);
        let before = session.machine.status(session.now().at).unwrap();
        assert_eq!(before.phase, Phase::Retrying);
        assert_eq!(before.retry.unwrap().attempt, 2);

        session.effects.clear();
        session.feed(Input::Continue { attended });

        assert!(session.machine.deadline().is_none());
        assert_eq!(refusal(&mut session), None);
        assert!(session.machine.state().grant().unwrap().tree.attended);
        let after = session.machine.status(session.now().at).unwrap();
        assert_eq!(after.phase, phase);
        assert!(after.retry.is_none());
        let (id, request) = session.request_body();
        assert_eq!((request.attempt, request.purpose), (2, purpose));
        let texts = texts(request.messages.iter().map(|message| &**message));
        match purpose {
            Purpose::Summary => assert_eq!(texts[0], "p"),
            _ => assert_eq!(texts, ["p"]),
        }

        // A late tick after waking does not send a duplicate request.
        session.feed(Input::Tick);
        assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));

        session.feed(Input::Replied {
            request: id,
            exchange: Box::new(answer("a")),
        });
        if purpose == Purpose::Summary {
            session.reply(answer("done"));
        }
        assert_eq!(outcome(&session), Outcome::Completed);
        assert!(State::replay(&session.log).is_ok());
    }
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
