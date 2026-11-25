//! Going back to an earlier context, and forward again.
use super::common::*;
use lh_core::conversation::Status;
use lh_session::{
    fold::State,
    machine::{Effect, Input},
    record::{Record, Seq},
};

fn rewind(session: &mut Session, to: Seq) {
    session.feed(Input::Rewind { to });
}

/// The number of the record that holds this text, or this call's result.
fn at(session: &Session, wanted: &str) -> Seq {
    let found = session.log.iter().position(|record| match record {
        Record::Message { message, .. } => {
            message.content.as_deref() == Some(wanted)
                || message.tool_call_id.as_deref() == Some(wanted)
        }
        _ => false,
    });

    found.expect("the log holds it") as Seq
}

fn context(session: &Session) -> Vec<String> {
    let slots = session.machine.state().context().iter();

    texts(slots.map(|slot| &*slot.message))
}

/// The refusal by name, with nothing written since `records`.
fn refused(session: &mut Session, name: &str, records: usize) {
    let mut refusals = Vec::new();

    session.effects.retain(|effect| match effect {
        Effect::Refused(error) => {
            refusals.push(error.name());
            false
        }
        _ => true,
    });

    assert_eq!(refusals, [name]);
    assert_eq!(session.log.len(), records);
}

fn talked() -> Session {
    let mut session = Session::new(auto());

    session.prompt("one");
    session.reply(answer("first"));
    session.prompt("two");
    session.reply(answer("second"));

    session
}

#[test]
fn a_rewind_restores_an_earlier_context_and_a_later_one_goes_forward_again() {
    let mut session = talked();
    let (first, second) = (at(&session, "first"), at(&session, "second"));

    rewind(&mut session, first);

    assert!(matches!(session.log.last(), Some(Record::Rewind { to }) if *to == first));
    assert!(matches!(session.effects.last(), Some(Effect::Sync)));
    assert_eq!(context(&session), ["one", "first"]);

    // The next prompt goes on from there, and the log still replays.
    session.prompt("three");
    let (request, body) = session.request_body();
    let sent = texts(body.messages.iter().map(|message| &**message));
    assert_eq!(sent, ["one", "first", "three"]);

    session.feed(Input::Replied {
        request,
        exchange: Box::new(answer("third")),
    });
    assert!(State::replay(&session.log).is_ok());

    // What was left behind is still in the log: a rewind returns to it.
    rewind(&mut session, second);
    assert_eq!(context(&session), ["one", "first", "two", "second"]);

    // The beginning is a point too: nothing is said there, the note of
    // what the session works with neither, so the next turn says it again.
    rewind(&mut session, 0);
    assert!(session.machine.state().context().is_empty());
    assert!(session.machine.state().note().is_some());
    assert!(State::replay(&session.log).is_ok());
}

#[test]
fn a_batch_of_calls_the_point_is_in_is_kept_whole() {
    let mut session = Session::new(auto());

    session.prompt("go");
    session.reply(calls(&[("a", "one"), ("b", "two")]));
    session.ran("a", Status::Exited);
    session.ran("b", Status::Exited);
    session.reply(answer("done"));

    let (prompt, last) = (at(&session, "go"), at(&session, "b"));
    let called = session.log.iter().position(|record| {
        matches!(record, Record::Message { message, .. } if !message.tool_calls.is_empty())
    });

    // From the reply that made the calls, and from the first result.
    for inside in [called.unwrap() as Seq, at(&session, "a")] {
        rewind(&mut session, inside);

        assert!(matches!(session.log.last(), Some(Record::Rewind { to }) if *to == last));
        assert_eq!(context(&session).len(), 4);

        rewind(&mut session, prompt);
        assert_eq!(context(&session), ["go"]);
    }
}

#[test]
fn a_rewind_that_cannot_be_or_changes_nothing_is_refused_and_writes_nothing() {
    let mut session = talked();
    let records = session.log.len();
    let (first, last) = (at(&session, "first"), records as Seq - 1);

    // Past the log, and the context in force.
    for to in [last + 1, Seq::MAX, last, at(&session, "second")] {
        rewind(&mut session, to);
        refused(&mut session, "NothingToRewind", records);
    }

    // A session at work is not rewound under its turn.
    session.prompt("three");
    let records = session.log.len();
    rewind(&mut session, first);
    refused(&mut session, "SessionBusy", records);

    session.reply(answer("third"));
    rewind(&mut session, first);
    assert_eq!(context(&session), ["one", "first"]);

    // There already.
    let records = session.log.len();
    rewind(&mut session, first);
    refused(&mut session, "NothingToRewind", records);
}

#[test]
fn rewind_clears_stale_ended_and_last_answer() {
    let mut session = talked();
    assert!(session.machine.state().ended().is_some());
    assert_eq!(
        session.machine.state().last_answer().map(|s| s.as_ref()),
        Some("second")
    );
    assert!(session.machine.runtime().ended.is_some());

    let first = at(&session, "first");
    rewind(&mut session, first);

    assert_eq!(session.machine.state().ended(), None);
    assert_eq!(session.machine.state().last_answer(), None);
    assert_eq!(session.machine.runtime().ended, None);

    // Replaying the log yields the exact same cleared state.
    let replayed = lh_session::fold::State::replay(&session.log).unwrap();
    assert_eq!(replayed.ended(), None);
    assert_eq!(replayed.last_answer(), None);
}
