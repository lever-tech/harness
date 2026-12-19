//! A reply that breaks off is progress: what it showed is kept, and the next
//! request goes on from it.
use super::common::*;
use lh_core::{
    conversation::{Message, Prompt, Role},
    error::Error,
};
use lh_session::{
    fold::State,
    machine::{Effect, Exchange, Input, Request},
    record::{Outcome, Record, Source},
};

const NOTE: &str = "stopped before it was complete";

/// A completed reply that said nothing but its reasoning.
fn reasoning_only(thought: &str) -> Exchange {
    Exchange {
        reasoning: thought.into(),
        ..exchange(Err(Error::new(Error::REASONING_ONLY)), 200)
    }
}

fn requests(session: &Session) -> usize {
    let request = |effect: &&Effect| matches!(effect, Effect::Request { .. });

    session.effects.iter().filter(request).count()
}

fn continued(message: &Message) -> bool {
    message.role == Role::User
        && message.prompt == Some(Prompt::Note)
        && message
            .content
            .as_deref()
            .is_some_and(|text| text.contains(NOTE))
}

/// The messages of `request` after its first `skip`.
fn tail(request: &Request, skip: usize) -> Vec<&Message> {
    let messages = request.messages.iter().skip(skip);

    messages.map(|message| &**message).collect()
}

#[test]
fn a_reasoning_only_reply_is_gone_on_from_once_then_fails() {
    let mut session = Session::new(auto());
    session.prompt("p");

    let (first, request) = session.request_body();
    let before = request.messages.len();
    session.feed(Input::Replied {
        request: first,
        exchange: Box::new(reasoning_only("thought one")),
    });

    // The reasoning is history, and the retry, sent at once, goes on from
    // it: the partial reply and then the note.
    let (second, request) = session.request_body();
    let added = tail(&request, before);
    assert_eq!(added.len(), 2);
    assert_eq!(added[0].role, Role::Assistant);
    assert_eq!(added[0].reasoning.as_deref(), Some("thought one"));
    assert_eq!(added[0].content, None);
    assert!(continued(added[1]));

    session.feed(Input::Replied {
        request: second,
        exchange: Box::new(reasoning_only("thought two")),
    });

    // Once is the bound: the second ends the turn, keeping its reasoning too.
    assert_eq!(requests(&session), 0);
    assert_eq!(outcome(&session), Outcome::Failed);
    let failure = session.log.iter().rev().find_map(|record| match record {
        Record::Done(done) => done.failure.as_ref(),
        _ => None,
    });
    let failure = failure.and_then(|failure| failure.error.as_deref());
    assert_eq!(failure, Some(Error::REASONING_ONLY));
    let kept = session.log.iter().filter(|record| {
        matches!(record, Record::Message { message, .. }
            if message.role == Role::Assistant && message.reasoning.is_some())
    });
    assert_eq!(kept.count(), 2);
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn a_new_call_may_go_on_once_again() {
    let mut session = Session::new(auto());
    session.prompt("p");

    session.reply(reasoning_only("one"));
    session.reply(calls(&[("c1", "ls")]));
    session.ran("c1", lh_core::conversation::Status::Exited);

    // The call that follows the tool result has its own one continue.
    session.reply(reasoning_only("two"));
    session.request();
}

#[test]
fn a_dropped_stream_keeps_text_and_reasoning_and_the_retry_carries_them() {
    let mut session = Session::new(auto());
    session.prompt("p");

    let (first, request) = session.request_body();
    let before = request.messages.len();
    let dropped = Exchange {
        content: "half".into(),
        reasoning: "because".into(),
        ..failed("IncompleteStream", 200)
    };
    session.feed(Input::Replied {
        request: first,
        exchange: Box::new(dropped),
    });

    let wait = session.machine.deadline().expect("a retry waits");
    let wait = wait.since(session.now().at);
    session.pass(wait);
    session.feed(Input::Tick);

    let (_, request) = session.request_body();
    let added = tail(&request, before);
    assert_eq!(added.len(), 2);
    assert_eq!(added[0].content.as_deref(), Some("half"));
    assert_eq!(added[0].reasoning.as_deref(), Some("because"));
    assert!(continued(added[1]));
}

#[test]
fn a_stall_retries_boundedly_keeping_partial_output_and_continue_builds_after_exhaustion() {
    // 1. A single mid-stream stall automatically retries, keeps partial output,
    // and completes without operator intervention.
    let mut session = Session::new(auto());
    session.prompt("p");

    let (first, request) = session.request_body();
    let before = request.messages.len();
    session.feed(Input::Replied {
        request: first,
        exchange: Box::new(Exchange {
            content: "first half".into(),
            reasoning: "thinking".into(),
            ..failed(Error::STALLED, 200)
        }),
    });

    let wait = session.machine.deadline().expect("a stall retry waits");
    let wait = wait.since(session.now().at);
    session.pass(wait);
    session.feed(Input::Tick);

    let (second, request) = session.request_body();
    let added = tail(&request, before);
    assert_eq!(added.len(), 2);
    assert_eq!(added[0].content.as_deref(), Some("first half"));
    assert_eq!(added[0].reasoning.as_deref(), Some("thinking"));
    assert!(continued(added[1]));
    session.feed(Input::Replied {
        request: second,
        exchange: Box::new(answer("second half")),
    });
    assert_eq!(outcome(&session), Outcome::Completed);

    // 2. Exhausting `STALLS` retries fails cleanly, keeps what it showed, and
    // manual `Continue` builds on it without rewinding.
    let mut session = Session::new(auto());
    session.prompt("p");
    for attempt in 0..=lh_session::retry::STALLS {
        let stalled = Exchange {
            content: if attempt == lh_session::retry::STALLS {
                "so far".into()
            } else {
                String::new()
            },
            reasoning: if attempt == lh_session::retry::STALLS {
                "thinking".into()
            } else {
                String::new()
            },
            ..failed(Error::STALLED, 200)
        };
        session.reply(stalled);
        if attempt < lh_session::retry::STALLS {
            let wait = session.machine.deadline().expect("stall retry waits");
            let wait = wait.since(session.now().at);
            session.pass(wait);
            session.feed(Input::Tick);
        }
    }
    assert_eq!(outcome(&session), Outcome::Failed);

    session.effects.clear();
    session.feed(Input::Continue { attended: false });

    let (_, request) = session.request_body();
    let said = tail(&request, 0);
    let partial = said[said.len() - 2];
    assert_eq!(partial.content.as_deref(), Some("so far"));
    assert_eq!(partial.reasoning.as_deref(), Some("thinking"));
    assert!(continued(said[said.len() - 1]));
    assert!(
        !session
            .log
            .iter()
            .any(|r| matches!(r, Record::Rewind { .. }))
    );
}

#[test]
fn a_whole_reply_after_a_continue_needs_no_note() {
    let mut session = Session::new(auto());
    session.prompt("p");

    session.reply(reasoning_only("thought"));
    session.reply(answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);

    // The note went with the retry; the next turn adds none.
    session.effects.clear();
    session.prompt("next");
    let (_, request) = session.request_body();
    let notes = request.messages.iter().filter(|message| continued(message));
    assert_eq!(notes.count(), 1);
    assert_eq!(
        request.messages.last().unwrap().content.as_deref(),
        Some("next")
    );
}

#[test]
fn only_the_reply_a_failed_request_left_is_one_that_broke_off() {
    // A request that failed and showed nothing waits for its retry.
    let mut session = Session::new(auto());
    session.prompt("p");
    session.reply(failed(Error::HTTP_STATUS, 503));
    assert!(matches!(session.log.last(), Some(Record::Attempt(_))));

    let said = |message: Message| Record::Message {
        message: Box::new(message),
        input: None,
        completions: Vec::new(),
    };
    let after = |record: &Record| {
        let mut state = State::replay(&session.log).unwrap();
        let source = Source::record(state.next());

        state.apply(record).unwrap();
        state.broken(source)
    };

    // What it showed is the record after it, and is the model's.
    let shown = said(Message::text(Role::Assistant, "so far".into()));
    assert!(after(&shown));
    // A word put in before the retry is nobody's broken reply.
    assert!(!after(&said(Message::note("a note".into()))));

    // Nor is a reply that comes later, the note between them.
    let mut state = State::replay(&session.log).unwrap();
    state.apply(&said(Message::note("a note".into()))).unwrap();
    let later = Source::record(state.next());
    state.apply(&shown).unwrap();
    assert!(!state.broken(later));
}
