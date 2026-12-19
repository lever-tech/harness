//! A warm request asks for the prefix the next turn would send, and changes
//! nothing of the conversation.
use super::common::*;
use lh_core::{
    conversation::{Message, Role},
    error::{Error, Fact},
    model::{Effort, ModelResult, Wire},
    record::Purpose,
    status::Phase,
    usage::{Speed, Usage},
};
use lh_session::{
    machine::{Effect, Exchange, Input, settings::SettingsChange},
    record::Record,
};

/// What a provider answers a warm with: an exchange that cost something.
fn measured(result: Result<ModelResult, Error>, metered: Usage) -> Exchange {
    Exchange {
        usage: Some(metered),
        cost_usd_estimate: Some(0.25),
        cold_usd_estimate: Some(0.5),
        ..exchange(result, 200)
    }
}

fn usage(prompt: u64, completion: u64) -> Usage {
    Usage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        cached_tokens: None,
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: None,
        cost_usd: None,
    }
}

fn spoke(text: &str) -> Result<ModelResult, Error> {
    Ok(ModelResult {
        message: Message::text(Role::Assistant, text.into()),
        usage: None,
        speed: Speed::default(),
        replaced: Vec::new(),
    })
}

fn warm(session: &mut Session, _key: u64) {
    session.feed(Input::Warm);
}

fn refused(session: &Session, _key: u64) -> Option<String> {
    session.effects.iter().find_map(|effect| match effect {
        Effect::Refused(error) => Some(error.name().to_owned()),
        _ => None,
    })
}

fn warmed(session: &Session) -> Option<Option<String>> {
    if session.machine.is_warming() {
        return None;
    }
    Some(refused(session, 0))
}

/// A session on `wire`, after one turn: the note, the prompt, and the answer.
fn wired(wire: Wire) -> Session {
    let mut log = opening();

    if let Record::Frame(frame) = &mut log[1] {
        frame.wire = wire;
    }

    let mut session = Session::resumed(auto(), log);
    session.prompt("task");
    session.reply(answer("done"));

    session
}

/// A session after one turn: the note, the prompt, and the answer.
fn answered() -> Session {
    wired(Wire::ChatCompletions)
}

#[test]
fn a_warm_asks_for_the_least_answer_each_wire_takes() {
    for (wire, least) in [
        (Wire::ChatCompletions, 1),
        (Wire::AnthropicMessages, 1),
        (Wire::GeminiInteractions, 1),
        // Responses takes no fewer than sixteen.
        (Wire::OpenaiResponses, 16),
    ] {
        let mut session = wired(wire);

        warm(&mut session, 7);

        let (_, request) = session.request_body();
        assert_eq!(request.purpose, Purpose::Warm);
        assert_eq!(request.frame.max_tokens, Some(least));
    }
}

#[test]
fn a_session_left_quiet_sends_no_warm_of_its_own() {
    let mut session = wired(Wire::AnthropicMessages);
    session.effects.clear();

    // No wake is asked for: nothing is scheduled against the hour a prompt
    // is kept.
    assert!(session.machine.deadline().is_none());

    // Two hours of quiet, past that hour, and the tick a machine asks for:
    // no request, no record, nothing. A warm pays the whole prefix read to
    // keep a cache the hour usually keeps anyway, so it is only ever the one
    // a person asks for.
    session.pass(2 * 60 * 60 * 1000);
    session.feed(Input::Tick);

    assert!(session.machine.deadline().is_none());
    assert!(
        session.effects.is_empty(),
        "{} effects",
        session.effects.len()
    );
    assert!(!session.log.iter().any(
        |record| matches!(record, Record::Attempt(attempt) if attempt.purpose == Purpose::Warm)
    ));

    // The prefix was there all along for a warm someone does ask for.
    warm(&mut session, 7);
    let (_, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Warm);
}

#[test]
fn a_warm_sends_the_present_prefix_and_writes_only_the_exchange() {
    let mut session = answered();
    let context: Vec<Message> = session
        .machine
        .state()
        .context()
        .iter()
        .map(|slot| (*slot.message).clone())
        .collect();
    let before = session.log.len();

    warm(&mut session, 7);

    // The prefix is what the next reply would send: the context as it is,
    // for the least answer the wire takes.
    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Warm);
    assert_eq!(request.frame.model, "m");
    assert_eq!(request.frame.max_tokens, Some(1));
    let sent: Vec<Message> = request.messages.iter().map(|m| (**m).clone()).collect();
    assert_eq!(sent, context);
    assert_eq!(session.phase(), Some(Phase::Requested));

    let exchange = measured(spoke("w"), usage(100, 1));
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(exchange),
    });

    // Only the exchange is written: no message, no turn, and the context as
    // it was.
    assert_eq!(session.log.len(), before + 1);
    let Record::Attempt(attempt) = session.log.last().unwrap() else {
        panic!("an attempt")
    };
    assert_eq!(attempt.purpose, Purpose::Warm);
    assert_eq!(attempt.http_status, 200);
    assert!(attempt.error.is_none());
    assert_eq!(attempt.usage.unwrap().prompt_tokens, 100);
    assert_eq!(attempt.cost_usd_estimate, Some(0.25));
    assert!(session.machine.state().turn().is_none());
    assert_eq!(session.machine.state().context().len(), context.len());
    assert_eq!(session.phase(), None);
    assert_eq!(warmed(&session), Some(None));
}

#[test]
fn a_warm_at_work_is_refused_and_changes_nothing() {
    let mut session = Session::new(auto());
    session.prompt("task");
    let before = session.log.len();

    warm(&mut session, 7);

    // The turn's own request is still the only one out.
    assert_eq!(refused(&session, 7), Some("SessionBusy".into()));
    assert_eq!(session.log.len(), before);
    assert_eq!(session.phase(), Some(Phase::Requested));
    let out = session
        .effects
        .iter()
        .filter(|effect| matches!(effect, Effect::Request { .. }));

    assert_eq!(out.count(), 1);
}

#[test]
fn a_warm_with_nothing_sent_is_refused() {
    let mut session = Session::new(auto());
    assert!(session.machine.state().context().is_empty());
    let before = session.log.len();

    warm(&mut session, 7);

    assert_eq!(refused(&session, 7), Some("NothingToWarm".into()));
    assert_eq!(session.log.len(), before);
    assert_eq!(session.phase(), None);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
}

#[test]
fn a_reply_the_budget_cut_is_what_a_warm_asked_for() {
    let mut session = answered();
    let before = session.log.len();

    warm(&mut session, 7);

    let id = session.request();
    // The provider counts the cache from when it got the prefix: the
    // request's own time is already gone from it.
    session.ms += 700;
    let cut = Err(Error::new("IncompleteResponse"));
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(cut, usage(100, 1))),
    });

    // The provider kept the prefix: the cut reply is normalized to success
    // before recording, so measurement, warmth, and usage totals stay clean.
    assert_eq!(session.log.len(), before + 1);
    let Record::Attempt(attempt) = session.log.last().unwrap() else {
        panic!("an attempt")
    };
    assert_eq!(attempt.purpose, Purpose::Warm);
    assert_eq!(attempt.error, None);
    assert!(attempt.detail.is_none());
    assert!(attempt.at.is_none());
    assert_eq!(attempt.usage.unwrap().completion_tokens, 1);
    assert_eq!(warmed(&session), Some(None));
    assert_eq!(session.phase(), None);
    let glance = session.machine.state().glance();
    assert_eq!(glance.measured.unwrap().prompt_tokens, 100);
    assert_eq!(attempt.ms, 700);
    assert_eq!(
        glance.measured_ms,
        attempt.ended_unix_ms.unwrap().before(attempt.ms)
    );

    assert_eq!(
        session.machine.state().measured_len(),
        session.machine.state().context().len()
    );
}

#[test]
fn a_warm_that_did_not_reach_the_provider_says_so() {
    let mut session = answered();

    warm(&mut session, 7);

    let id = session.request();
    let failed = Err(Error::new("HttpStatus").with(Fact::Status(503)));
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(failed, usage(0, 0))),
    });

    assert_eq!(warmed(&session), Some(Some("HttpStatus".into())));
    assert_eq!(session.phase(), None);
    assert!(session.machine.state().turn().is_none());
}

#[test]
fn a_prompt_that_waits_for_a_warm_takes_its_turn_after() {
    let mut session = answered();
    let turns = session.machine.state().turns();

    warm(&mut session, 7);
    let warm_id = session.request();
    session.prompt("more");
    assert!(session.machine.state().turn().is_none());

    session.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(measured(spoke("w"), usage(100, 1))),
    });

    // What came while the prefix went begins its turn now, and the warm is
    // no turn of the session's.
    assert_eq!(session.machine.state().turns(), turns + 1);
    let (_, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    let last = request.messages.last().unwrap();
    assert_eq!(last.content.as_deref(), Some("more"));
}

#[test]
fn unresolved_settings_during_a_warm_are_refused_and_resolved_ones_settle_after() {
    let mut session = answered();
    warm(&mut session, 7);
    let warm_id = session.request();
    assert!(!session.machine.is_idle());
    let before = session.log.len();

    session.effects.clear();
    session.feed(Input::Settings {
        change: Box::new(SettingsChange {
            profile: Some("other".into()),
            ..SettingsChange::default()
        }),
    });
    assert_eq!(refused(&session, 8), Some("InvalidSettings".into()));
    assert_eq!(session.log.len(), before);

    session.effects.clear();
    session.feed(Input::Settings {
        change: Box::new(SettingsChange {
            shell: Some(("shell".into(), vec!["bash".into()])),
            ..SettingsChange::default()
        }),
    });
    assert_eq!(refused(&session, 9), Some("InvalidSettings".into()));
    assert_eq!(session.log.len(), before);

    // A resolved profile switch defers during warm and settles once warm ends.
    let mut frame = session.machine.state().frame().unwrap().clone();
    frame.model = "other-model".into();
    let mut next_config = auto();
    next_config.grant.own.profile = "other".into();
    session.effects.clear();
    session.feed(Input::Settings {
        change: Box::new(SettingsChange {
            profile: Some("other".into()),
            frame: Some(frame),
            config: Some(next_config),
            ..SettingsChange::default()
        }),
    });
    assert_eq!(refused(&session, 10), None);
    assert!(session.machine.settings_pending());
    assert_eq!(session.log.len(), before);

    session.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(measured(spoke("w"), usage(100, 1))),
    });
    assert!(!session.machine.settings_pending());
    assert_eq!(session.machine.state().glance().profile, "other");
    assert_eq!(session.machine.state().glance().model, "other-model");
}

#[test]
fn name_and_effort_during_a_warm_settle_when_it_ends() {
    let mut session = answered();
    warm(&mut session, 7);
    let warm_id = session.request();
    let before = session.log.len();

    session.effects.clear();
    session.feed(Input::Settings {
        change: Box::new(SettingsChange {
            name: Some(Some("renamed".into())),
            effort: Some(Some(Effort::High)),
            ..SettingsChange::default()
        }),
    });

    assert_eq!(refused(&session, 8), None);
    assert!(session.machine.settings_pending());
    // Name commits immediately during warm; effort stays deferred until warm ends.
    assert_eq!(session.log.len(), before + 1);
    assert_eq!(
        session.machine.state().settings().unwrap().name.as_deref(),
        Some("renamed")
    );
    assert_eq!(session.machine.state().settings().unwrap().effort, None);

    session.prompt("next");
    session.effects.clear();
    session.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(measured(spoke("w"), usage(100, 1))),
    });

    assert_eq!(warmed(&session), Some(None));
    let settings_pos = session
        .effects
        .iter()
        .position(|effect| matches!(effect, Effect::Append(record) if matches!(record.as_ref(), Record::Settings(_))))
        .expect("settings record appended");
    assert!(!session.has(|effect| matches!(effect, Effect::Append(record) if matches!(record.as_ref(), Record::Frame(_)))));
    assert!(!session.machine.is_warming());
    let _ = settings_pos;
    assert!(!session.machine.settings_pending());
    let settings = session.machine.state().settings().unwrap();
    assert_eq!(settings.name.as_deref(), Some("renamed"));
    assert_eq!(settings.effort, Some(Effort::High));
    assert_eq!(session.machine.state().glance().effort, Some(Effort::High));

    // The queued prompt begins after settings settled, so its request carries
    // the updated effort.
    let (_, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    assert_eq!(request.effort, Some(Effort::High));
}

#[test]
fn stopping_a_warm_waits_for_replied_records_usage_and_does_not_strand_stopping() {
    let mut session = answered();
    let done_before = session
        .log
        .iter()
        .filter(|record| matches!(record, Record::Done(_)))
        .count();

    warm(&mut session, 7);
    let warm_id = session.request();

    session.feed(Input::Settings {
        change: Box::new(SettingsChange {
            effort: Some(Some(Effort::High)),
            ..SettingsChange::default()
        }),
    });
    assert!(session.machine.settings_pending());

    session.effects.clear();
    session.feed(Input::Stop);

    assert!(session.has(|effect| matches!(effect, Effect::Abort { id } if *id == warm_id)));
    assert_eq!(session.phase(), Some(Phase::Stopping));
    assert!(session.machine.is_warming());

    // The aborted warm reports back with metered usage, which is recorded
    // before settling pending settings and returning to idle.
    session.effects.clear();
    session.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(measured(Err(Error::new(Error::CANCELLED)), usage(95, 1))),
    });

    assert_eq!(warmed(&session), Some(Some(Error::CANCELLED.into())));
    assert!(session.machine.is_idle());
    assert_eq!(session.phase(), None);
    assert!(session.machine.state().turn().is_none());
    assert!(!session.machine.settings_pending());
    assert_eq!(
        session.machine.state().settings().unwrap().effort,
        Some(Effort::High),
    );
    let attempt = session
        .log
        .iter()
        .rev()
        .find_map(|record| match record {
            Record::Attempt(attempt) => Some(attempt),
            _ => None,
        })
        .expect("cancelled warm attempt recorded");
    assert_eq!(attempt.purpose, Purpose::Warm);
    assert_eq!(attempt.error.as_deref(), Some(Error::CANCELLED));
    assert_eq!(attempt.usage.unwrap().prompt_tokens, 95);
    assert_eq!(session.machine.state().usage().prompt, 95);

    let done_after = session
        .log
        .iter()
        .filter(|record| matches!(record, Record::Done(_)))
        .count();
    assert_eq!(done_after, done_before);

    // A subsequent turn runs to completion: `stopping` was not stranded.
    session.prompt("after");
    session.reply(answer("ok"));
    assert!(session.machine.is_idle());
    assert_eq!(
        session
            .machine
            .state()
            .context()
            .last()
            .unwrap()
            .message
            .content
            .as_deref(),
        Some("ok"),
    );
}

#[test]
fn stopping_a_warm_withdraws_queued_prompts() {
    let mut session = answered();
    let turns = session.machine.state().turns();

    warm(&mut session, 7);
    let warm_id = session.request();
    session.prompt("queued");
    assert_eq!(session.machine.state().queue().len(), 1);
    let queued_id = session.machine.state().queue()[0].id;

    session.effects.clear();
    session.feed(Input::Stop);
    assert!(session.has(|effect| matches!(effect, Effect::Abort { id } if *id == warm_id)));
    assert_eq!(session.phase(), Some(Phase::Stopping));

    session.effects.clear();
    session.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(measured(Err(Error::new(Error::CANCELLED)), usage(80, 0))),
    });

    assert_eq!(warmed(&session), Some(Some(Error::CANCELLED.into())));
    assert!(session.machine.is_idle());
    assert!(session.machine.state().turn().is_none());
    assert_eq!(session.machine.state().turns(), turns);
    assert!(session.machine.state().queue().is_empty());
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
    assert!(matches!(
        session.log.last(),
        Some(Record::Withdrawn { inputs }) if inputs == &[queued_id]
    ));
}

#[test]
fn steering_a_warm_records_metered_usage_and_delivers_queued_prompt() {
    let mut session = answered();

    warm(&mut session, 7);
    let warm_id = session.request();
    session.prompt("urgent");
    assert_eq!(session.machine.state().queue().len(), 1);

    session.effects.clear();
    session.feed(Input::Steer);
    assert!(session.has(|effect| matches!(effect, Effect::Abort { id } if *id == warm_id)));
    assert_eq!(session.phase(), Some(Phase::Stopping));

    session.effects.clear();
    session.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(measured(Err(Error::new(Error::CANCELLED)), usage(70, 0))),
    });

    assert_eq!(session.machine.state().usage().prompt, 70);
    assert!(session.machine.state().queue().is_empty());

    let (_, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    assert_eq!(
        request.messages.last().unwrap().content.as_deref(),
        Some("urgent")
    );
}

#[test]
fn pending_settings_settle_when_a_warm_fails() {
    let mut session = answered();

    warm(&mut session, 7);
    let warm_id = session.request();

    session.feed(Input::Settings {
        change: Box::new(SettingsChange {
            name: Some(Some("after-fail".into())),
            effort: Some(Some(Effort::Low)),
            ..SettingsChange::default()
        }),
    });
    assert!(session.machine.settings_pending());

    session.effects.clear();
    let failed = Err(Error::new("HttpStatus").with(Fact::Status(503)));
    session.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(measured(failed, usage(0, 0))),
    });

    assert_eq!(warmed(&session), Some(Some("HttpStatus".into())));
    let settings_pos = session
        .effects
        .iter()
        .position(|effect| matches!(effect, Effect::Append(record) if matches!(record.as_ref(), Record::Settings(_))))
        .expect("settings record appended");
    assert!(!session.has(|effect| matches!(effect, Effect::Append(record) if matches!(record.as_ref(), Record::Frame(_)))));
    assert!(!session.machine.is_warming());
    let _ = settings_pos;
    assert!(!session.machine.settings_pending());
    assert!(session.machine.is_idle());
    let settings = session.machine.state().settings().unwrap();
    assert_eq!(settings.name.as_deref(), Some("after-fail"));
    assert_eq!(settings.effort, Some(Effort::Low));
    assert_eq!(session.machine.state().glance().effort, Some(Effort::Low));
}

#[test]
fn a_cut_warm_keeps_usage_clean_and_updates_measured_len_after_rewind() {
    let mut session = Session::new(auto());
    session.prompt("first");
    let id = session.request();
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("one"), usage(80, 10))),
    });
    let first_reply = session
        .log
        .iter()
        .rposition(|record| matches!(record, Record::Message { .. }))
        .unwrap() as u64;

    session.prompt("second");
    let id = session.request();
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("two"), usage(160, 10))),
    });

    session.feed(Input::Rewind { to: first_reply });
    assert!(session.machine.state().measured().is_none());
    assert_eq!(session.machine.state().measured_len(), 0);
    assert!(!session.machine.state().context().is_empty());

    session.ms += 5_000;
    warm(&mut session, 7);
    let id = session.request();
    session.ms += 700;
    let cut = Err(Error::new("IncompleteResponse"));
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(cut, usage(80, 1))),
    });

    let Record::Attempt(attempt) = session.log.last().unwrap() else {
        panic!("an attempt")
    };
    assert_eq!(attempt.purpose, Purpose::Warm);
    assert_eq!(attempt.error, None);
    let glance = session.machine.state().glance();
    assert_eq!(glance.measured.unwrap().prompt_tokens, 80);
    assert_eq!(attempt.ms, 700);
    assert_eq!(
        glance.measured_ms,
        attempt.ended_unix_ms.unwrap().before(attempt.ms)
    );
    assert!(glance.usage.complete);
    assert_eq!(glance.usage.unknown, 0);
    assert_eq!(
        session.machine.state().measured_len(),
        session.machine.state().context().len()
    );
}

#[test]
fn a_cut_warm_without_usage_normalizes_error_without_updating_measurement() {
    let mut session = Session::new(auto());
    session.prompt("first");
    let id = session.request();
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("one"), usage(80, 10))),
    });

    let measured_before = session.machine.state().glance().measured;
    let measured_ms_before = session.machine.state().glance().measured_ms;
    let measured_len_before = session.machine.state().measured_len();

    session.ms += 5_000;
    warm(&mut session, 7);
    let id = session.request();
    let mut exchange = measured(Err(Error::new("IncompleteResponse")), usage(0, 0));
    exchange.usage = None;
    exchange.cost_usd_estimate = None;
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(exchange),
    });

    let Record::Attempt(attempt) = session.log.last().unwrap() else {
        panic!("an attempt")
    };
    assert_eq!(attempt.purpose, Purpose::Warm);
    assert_eq!(attempt.error, None);
    let glance = session.machine.state().glance();
    assert_eq!(glance.measured, measured_before);
    assert_eq!(glance.measured_ms, measured_ms_before);
    assert_eq!(session.machine.state().measured_len(), measured_len_before);
    assert!(!glance.usage.complete);
    assert!(glance.usage.unmetered);
}

#[test]
fn a_non_cut_warm_after_rewind_updates_measured_len() {
    let mut session = Session::new(auto());
    session.prompt("first");
    let id = session.request();
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("one"), usage(80, 10))),
    });
    let first_reply = session
        .log
        .iter()
        .rposition(|record| matches!(record, Record::Message { .. }))
        .unwrap() as u64;

    session.prompt("second");
    let id = session.request();
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("two"), usage(160, 10))),
    });

    session.feed(Input::Rewind { to: first_reply });
    assert!(session.machine.state().measured().is_none());
    assert_eq!(session.machine.state().measured_len(), 0);

    session.ms += 5_000;
    warm(&mut session, 7);
    let id = session.request();
    session.ms += 700;
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("w"), usage(80, 1))),
    });

    let Record::Attempt(attempt) = session.log.last().unwrap() else {
        panic!("an attempt")
    };
    assert_eq!(attempt.purpose, Purpose::Warm);
    assert_eq!(attempt.error, None);
    let glance = session.machine.state().glance();
    assert_eq!(glance.measured.unwrap().prompt_tokens, 80);
    assert_eq!(attempt.ms, 700);
    assert_eq!(
        glance.measured_ms,
        attempt.ended_unix_ms.unwrap().before(attempt.ms)
    );
    assert_eq!(
        session.machine.state().measured_len(),
        session.machine.state().context().len()
    );
}

#[test]
fn compact_staged_during_warm_runs_on_success_drops_on_stop_and_carries_on_steer() {
    // 1. Warm with existing new work succeeds -> starts standalone compact turn.
    let mut session = Session::new(auto());
    session.prompt("hello");
    let id = session.request();
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("world"), usage(50, 10))),
    });
    session.ms += 5_000;
    warm(&mut session, 1);
    let warm_id = session.request();
    assert!(session.machine.runtime().can_compact);
    session.feed(Input::Compact {
        focus: Some("keep facts".into()),
    });
    assert!(session.machine.runtime().pending.compact);
    session.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(measured(spoke("ok"), usage(50, 1))),
    });
    let (summary_id, summary_req) = session.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    session.feed(Input::Replied {
        request: summary_id,
        exchange: Box::new(measured(spoke("summary"), usage(20, 5))),
    });
    assert_eq!(session.phase(), None);
    assert!(!session.machine.runtime().pending.compact);

    // 2. Warm stopped via Input::Stop drops the staged compact.
    let mut stopped = Session::new(auto());
    stopped.prompt("hello");
    let id = stopped.request();
    stopped.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("world"), usage(50, 10))),
    });
    stopped.ms += 5_000;
    warm(&mut stopped, 2);
    let warm_id = stopped.request();
    stopped.feed(Input::Compact { focus: None });
    assert!(stopped.machine.runtime().pending.compact);
    stopped.feed(Input::Stop);
    assert!(!stopped.machine.runtime().pending.compact);
    stopped.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(cancelled("")),
    });
    assert_eq!(stopped.phase(), None);
    assert!(!stopped.machine.runtime().pending.compact);

    // 3. Steered prompt during warm carries pending_compact into the new turn.
    let mut steered = Session::new(auto());
    steered.prompt("hello");
    let id = steered.request();
    steered.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("world"), usage(50, 10))),
    });
    steered.ms += 5_000;
    warm(&mut steered, 3);
    let warm_id = steered.request();
    steered.feed(Input::Compact {
        focus: Some("carry over".into()),
    });
    steered.prompt("new work");
    steered.feed(Input::Steer);
    steered.feed(Input::Replied {
        request: warm_id,
        exchange: Box::new(cancelled("")),
    });
    // The new turn starts by running the staged compact before answering "new work".
    let (summary_id, summary_req) = steered.request_body();
    assert_eq!(summary_req.purpose, Purpose::Summary);
    steered.feed(Input::Replied {
        request: summary_id,
        exchange: Box::new(measured(spoke("checkpoint"), usage(20, 5))),
    });
    let reply_id = steered.request();
    steered.feed(Input::Replied {
        request: reply_id,
        exchange: Box::new(measured(spoke("answered"), usage(30, 5))),
    });
    assert_eq!(steered.phase(), None);
}

/// Whether a warm would be taken: a prefix to keep, and no turn of the
/// session's own in the way.
#[test]
fn can_warm_is_the_prefix_a_turn_has_written() {
    let mut session = Session::new(auto());
    assert_eq!(session.machine.runtime().can_warm, Some(false));

    session.prompt("hello");
    let id = session.request();
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(spoke("world"), usage(50, 10))),
    });
    assert_eq!(session.machine.runtime().can_warm, Some(true));

    // A turn at work is no time to ask the provider to keep anything.
    session.prompt("again");
    let _ = session.request();
    assert_eq!(session.machine.runtime().can_warm, Some(false));
}
