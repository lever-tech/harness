//! A turn stays open after the model's answer while agents the session
//! started may have more to say.
use super::common::*;
use lh_core::{conversation::Role, record::InputOrigin, status::Phase};
use lh_session::{
    machine::{Config, Effect, Input},
    record::{Outcome, Record},
};
use serde_json::json;

/// A session that started the agent `worker` before.
fn parent(config: Config) -> Session {
    let mut log = opening();
    log.push(Record::Child {
        name: "worker".into(),
        profile: "coder".into(),
        dispatch: None,
    });

    Session::resumed(config, log)
}

/// What the agents say while a turn rests for them, as their owner tells it.
fn told(session: &mut Session, key: u64, text: &str) {
    session.feed(Input::Prompt {
        own: None,
        attended: false,
        client: "0000000000000001".into(),
        key,
        text: text.into(),
        files: Vec::new(),
        origin: InputOrigin::Children,
        grant: None,
    });
}

#[test]
fn an_answer_rests_for_the_agents_and_what_they_say_joins_the_turn() {
    let mut session = parent(config(json!({})));
    session.prompt("go");
    session.reply(answer("the worker is on it"));

    // The answer is kept, and the turn is not over.
    let key = session.rest();
    assert_eq!(session.phase(), Some(Phase::Agents));
    assert_eq!(session.kinds().last().unwrap(), "message:assistant");

    // An answer to another rest ends nothing.
    session.feed(Input::Rested { key: key + 1 });
    assert_eq!(session.phase(), Some(Phase::Agents));

    told(&mut session, key, "worker (coder): done\nfixed");
    let (_, request) = session.request_body();
    let last = request.messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(last.content.as_deref(), Some("worker (coder): done\nfixed"));

    // The same word twice is taken once.
    told(&mut session, key, "worker (coder): done\nfixed");
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));

    // The next answer rests under a later key, and then nothing is left.
    let id = session.machine.state().turn().unwrap().number;
    session.feed(Input::Replied {
        request: 2,
        exchange: Box::new(answer("the worker fixed it")),
    });
    assert!(session.rest() > key);
    session.feed(Input::Rested { key: key + 1 });

    assert_eq!(outcome(&session), Outcome::Completed);
    assert_eq!(session.machine.state().turns(), id);
    assert_eq!(session.phase(), None);
}

#[test]
fn a_resting_turn_takes_the_users_word_and_a_stop_ends_it() {
    let mut session = parent(config(json!({})));
    session.prompt("go");
    session.reply(answer("started"));
    session.rest();

    session.prompt("and how is it going?");
    let (_, request) = session.request_body();
    let said = request.messages.last().unwrap().content.as_deref();
    assert_eq!(said, Some("and how is it going?"));

    session.feed(Input::Replied {
        request: 2,
        exchange: Box::new(answer("still running")),
    });
    session.rest();
    session.feed(Input::Stop);

    assert_eq!(outcome(&session), Outcome::Cancelled);
    assert_eq!(session.phase(), None);
}

#[test]
fn what_agents_say_starts_no_turn_and_a_session_without_agents_does_not_rest() {
    let mut session = parent(config(json!({})));
    let before = session.log.len();
    told(&mut session, 1, "worker (coder): done");
    assert_eq!(session.log.len(), before);
    assert!(session.effects.is_empty());

    let mut alone = Session::new(config(json!({})));
    alone.prompt("go");
    alone.reply(answer("done"));
    assert!(!alone.has(|effect| matches!(effect, Effect::Rest { .. })));
    assert_eq!(outcome(&alone), Outcome::Completed);
}
