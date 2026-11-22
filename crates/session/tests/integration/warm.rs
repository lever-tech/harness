//! A warm request asks for the prefix the next turn would send, and changes
//! nothing of the conversation.
use super::common::*;
use lh_core::{
    conversation::{Message, Role},
    error::{Error, Fact},
    model::{ModelResult, Wire},
    status::Phase,
    usage::{Speed, Usage},
};
use lh_session::{
    machine::{Effect, Exchange, Input, Purpose},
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

fn warm(session: &mut Session, key: u64) {
    session.feed(Input::Warm {
        client: CLIENT.into(),
        key,
    });
}

fn refused(session: &Session, key: u64) -> Option<String> {
    let refused = |effect: &Effect| match effect {
        Effect::Refused {
            client,
            key: asked,
            error,
        } if client == CLIENT && *asked == key => Some(error.name().to_owned()),
        _ => None,
    };

    session.effects.iter().find_map(refused)
}

fn warmed(session: &Session) -> Option<Option<String>> {
    session.effects.iter().find_map(|effect| match effect {
        Effect::Warmed { error } => Some(error.as_ref().map(|error| error.name().to_owned())),
        _ => None,
    })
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
    assert!(!attempt.summary);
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
    let cut = Err(Error::new("IncompleteResponse"));
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(measured(cut, usage(100, 1))),
    });

    // The provider kept the prefix: what it metered is written, the word it
    // said of a cut reply with it, and the session is idle.
    assert_eq!(session.log.len(), before + 1);
    let Record::Attempt(attempt) = session.log.last().unwrap() else {
        panic!("an attempt")
    };
    assert_eq!(attempt.error.as_deref(), Some("IncompleteResponse"));
    assert_eq!(attempt.usage.unwrap().completion_tokens, 1);
    assert_eq!(warmed(&session), Some(None));
    assert_eq!(session.phase(), None);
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
