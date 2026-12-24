//! Going on by itself when the limit a turn failed on resets.
use super::common::*;
use lh_client::record::{EditKind, Outcome, Record};
use lh_core::{model::ModelResult, time::Wall, usage::Usage};
use lh_session::{
    fold::State,
    machine::{Config, Effect, Exchange, Input},
};

const HOUR: u64 = 60 * 60 * 1000;

/// A refusal on a limit that is over after `retry_after_ms`.
fn limited(retry_after_ms: Option<u64>) -> Exchange {
    Exchange {
        retry_after_ms,
        ..failed("HttpStatus", 429)
    }
}

/// A retry budget that waits for nothing: the first refusal ends the turn.
fn unretried() -> Config {
    let mut config = auto();
    config.retry.elapsed_ms = 0;
    config
}

/// An answer the provider metered at `prompt_tokens`.
fn measured(prompt_tokens: u64) -> Exchange {
    let mut exchange = answer("first");
    let usage = Usage {
        prompt_tokens,
        completion_tokens: 1,
        cached_tokens: None,
        cache_write_tokens: None,
        cache_write_1h_tokens: None,
        reasoning_tokens: None,
        cost_usd: None,
    };
    exchange.usage = Some(usage);
    if let Ok(ModelResult { usage: metered, .. }) = &mut exchange.result {
        *metered = Some(usage);
    }
    exchange
}

/// A session that answered once, at `tokens` of context, and then failed on a
/// limit that is over in `hours`.
fn stopped(tokens: u64, hours: u64) -> Session {
    let mut session = Session::new(unretried());

    session.prompt("one");
    session.reply(measured(tokens));
    session.prompt("two");
    session.reply(limited(Some(hours * HOUR)));
    session
}

fn resets(session: &Session) -> Option<Wall> {
    session.machine.state().ended()?.resets_ms
}

fn resumes(session: &Session) -> Option<Wall> {
    session.machine.state().resumes()
}

fn refused(session: &Session) -> bool {
    session
        .has(|effect| matches!(effect, Effect::Refused(error) if error.name() == "NothingToResume"))
}

fn refreshes(session: &Session) -> usize {
    let refresh = |record: &&Record| matches!(record, Record::Edit(edit) if edit.kind == EditKind::Compaction);

    session.log.iter().filter(refresh).count()
}

#[test]
fn a_turn_that_failed_on_a_limit_says_when_it_resets() {
    let session = stopped(100, 2);
    assert_eq!(resets(&session), Some(session.now().wall.after(2 * HOUR)));

    // What the provider last said of its windows, where the refusal is bare.
    let mut session = Session::new(unretried());
    session.prompt("one");
    let at = session.now().wall.after(HOUR);
    session.reply(Exchange {
        resets_ms: Some(at),
        ..limited(None)
    });
    assert_eq!(resets(&session), Some(at));

    // Another failure, a wait nobody named and one past every plan are none.
    let far = 40 * 24 * HOUR;
    for exchange in [
        Exchange {
            retry_after_ms: Some(HOUR),
            ..failed("HttpStatus", 500)
        },
        limited(None),
        limited(Some(far)),
    ] {
        let mut session = Session::new(unretried());
        session.prompt("one");
        session.reply(exchange);
        assert_eq!(resets(&session), None);

        session.feed(Input::Resume { on: true });
        assert!(refused(&session));
    }
}

#[test]
fn it_goes_on_at_the_reset_and_only_for_one_yes() {
    let mut session = stopped(100, 2);
    session.feed(Input::Resume { on: true });
    assert_eq!(resumes(&session), resets(&session));
    // A second yes writes nothing.
    let written = session.log.len();
    session.feed(Input::Resume { on: true });
    assert_eq!(session.log.len(), written);

    session.pass(HOUR);
    session.feed(Input::Due);
    assert_eq!(session.log.len(), written, "before its time");

    session.pass(HOUR);
    session.feed(Input::Due);
    assert_eq!(resumes(&session), None);

    // The limit is there again: the turn ends, and nothing waits.
    session.reply(limited(Some(HOUR)));
    assert!(
        matches!(session.log.last(), Some(Record::Done(done)) if done.outcome == Outcome::Failed)
    );
    assert!(resets(&session).is_some());
    assert_eq!(resumes(&session), None);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn a_wait_outlives_its_owner_and_ends_with_the_next_prompt_or_a_no() {
    let mut session = stopped(100, 2);
    session.feed(Input::Resume { on: true });

    let mut again = Session::resumed(unretried(), session.log.clone());
    assert_eq!(resumes(&again), resumes(&session));
    let now = again.now();
    let effects = again.machine.recover(now);
    again.take(effects);
    assert!(again.machine.is_idle());

    again.feed(Input::Resume { on: false });
    assert_eq!(resumes(&again), None);
    assert!(resets(&again).is_some(), "it can be asked for again");

    session.prompt("three");
    assert_eq!(resumes(&session), None);
}

#[test]
fn a_childs_answer_waits_for_the_reset_too() {
    let mut session = stopped(100, 2);
    session.feed(Input::Resume { on: true });

    let child = serde_json::from_value(serde_json::json!(
        {"type": "child", "name": "review", "profile": "reviewer"}
    ));
    let mut log = session.log.clone();
    log.push(child.unwrap());
    let mut session = Session::resumed(unretried(), log);

    session.feed(Input::Completed(completion(
        "review",
        "agent-review-1",
        "done",
    )));
    assert!(session.machine.is_idle(), "it would meet the limit");

    session.pass(3 * HOUR);
    session.feed(Input::Due);
    assert!(session.machine.state().unread_completions().is_empty());
}

#[test]
fn a_large_context_the_provider_let_go_of_is_refreshed_before_it_goes_on() {
    for (tokens, hours, wanted) in [(158_000, 2, 1), (158_000, 0, 0), (20_000, 2, 0)] {
        let mut session = stopped(tokens, hours.max(1));
        if hours == 0 {
            // Back within the hour: another session's use ended the wait.
            session = Session::new(unretried());
            session.prompt("one");
            session.reply(measured(tokens));
            session.prompt("two");
            session.reply(limited(Some(HOUR / 2)));
        }
        session.feed(Input::Resume { on: true });

        session.pass(hours.max(1) * HOUR / if hours == 0 { 2 } else { 1 });
        session.feed(Input::Due);

        assert_eq!(refreshes(&session), wanted, "{tokens} after {hours}h");
        let (_, request) = session.request_body();
        let said = texts(request.messages.iter().map(|message| &**message));
        assert!(said.iter().any(|text| text == "two"), "{said:?}");
    }
}
