//! Going back to an earlier context, and forward again.
use super::common::*;
use lh_core::conversation::Status;
use lh_session::{
    fold::{Slot, State},
    history::History,
    machine::{Effect, Input},
    record::{Record, Seq, Source},
};
use std::sync::Arc;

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
    placed(&session);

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
    placed(&session);

    // The beginning is a point too: nothing is said there, the note of
    // what the session works with neither, so the next turn says it again.
    rewind(&mut session, 0);
    assert!(session.machine.state().context().is_empty());
    assert!(session.machine.state().note().is_some());
    assert!(State::replay(&session.log).is_ok());
}

/// The timeline of a session says the conversation is at a point exactly
/// when the fold's own context there is the one in force: where the timeline
/// places a point and where the fold does cannot disagree.
fn placed(session: &Session) {
    let state = session.machine.state();
    let now = sources(state.context());
    let history = folded(session);

    for (index, point) in history.timeline().points().iter().enumerate() {
        let then = (state.context_at(point.to)).map(|slots| sources(&slots));

        assert_eq!(
            history.timeline().here(index),
            then.as_ref() == Some(&now),
            "point {index} at record {}",
            point.to
        );
    }
}

/// The calls of the context that have no result yet, in order.
fn pending(session: &Session) -> Vec<String> {
    let calls = session.machine.state().pending_calls();

    (calls.iter()).map(|call| call.id.to_string()).collect()
}

/// The records a context holds, by the record each came from.
fn sources(slots: &[Slot]) -> Vec<Source> {
    slots.iter().map(|slot| slot.source).collect()
}

/// The records of `session`, as a history folds them.
fn folded(session: &Session) -> History {
    let records = (session.log.iter())
        .cloned()
        .map(Arc::new)
        .collect::<Vec<_>>();

    History::of(0, &records)
}

#[test]
fn going_to_where_a_branch_ended_restores_its_context() {
    let mut session = talked();
    let two = at(&session, "two");

    // Back to before the second prompt: the branch it leaves ended where the
    // answer to it did.
    rewind(&mut session, two - 1);
    assert_eq!(context(&session), ["one", "first"]);

    let history = folded(&session);
    let points = history.timeline().points();
    let ended = points.last().filter(|point| point.prompt.is_none());
    let ended = ended.expect("the branch the rewind left has an end");
    let (to, parent) = (ended.to, ended.parent);

    // It hangs under the prompt whose branch it ends.
    let under = parent.map(|parent| &points[parent]);
    assert_eq!(under.and_then(|point| point.prompt.as_deref()), Some("two"));

    // Going there restores exactly what that branch's last request sent.
    rewind(&mut session, to);
    assert_eq!(context(&session), ["one", "first", "two", "second"]);
    assert!(State::replay(&session.log).is_ok());
    placed(&session);

    // Every point of the timeline is a context a request could send, and the
    // one the conversation stands at is the one it went to.
    for point in folded(&session).timeline().points() {
        assert!(
            session.machine.state().context_at(point.to).is_some(),
            "record {} names no context",
            point.to
        );
    }
    let history = folded(&session);
    let current = history.timeline().current().expect("a point is current");
    assert_eq!(history.timeline().points()[current].prompt, None);
}

#[test]
fn to_before_a_prompt_the_context_is_what_it_was_before_it() {
    let mut session = talked();
    let (one, two) = (at(&session, "one"), at(&session, "two"));

    for (prompt, text, before) in [
        (two, "two", vec!["one".to_owned(), "first".into()]),
        (one, "one", Vec::new()),
    ] {
        rewind(&mut session, prompt - 1);
        assert_eq!(context(&session), before, "{text}");
        placed(&session);
    }
}

#[test]
fn a_point_inside_a_batch_of_calls_goes_on_with_the_calls_still_to_come() {
    let mut session = Session::new(auto());

    session.prompt("go");
    session.reply(calls(&[("a", "one"), ("b", "two")]));
    session.ran("a", Status::Exited);
    session.ran("b", Status::Exited);
    session.reply(answer("done"));

    let (prompt, first, last) = (at(&session, "go"), at(&session, "a"), at(&session, "b"));
    let called = session.log.iter().position(|record| {
        matches!(record, Record::Message { message, .. } if !message.tool_calls.is_empty())
    });
    let called = called.unwrap() as Seq;

    // From the reply that made the calls: both of them are still to come,
    // and the point is where it says rather than the end of the batch.
    rewind(&mut session, called);
    assert_eq!(context(&session), ["go", ""]);
    assert_eq!(pending(&session), ["a", "b"]);
    assert!(session.machine.runtime().can_continue);
    placed(&session);

    // From the first result: its call is answered, and the second is what
    // the turn goes on with.
    rewind(&mut session, first);
    assert_eq!(context(&session), ["go", "", "exit -1"]);
    assert_eq!(pending(&session), ["b"]);

    // Going on runs it again, with no prompt of the person's: the request
    // that follows carries what it said and nothing else.
    session.effects.clear();
    session.feed(Input::Continue { attended: false });
    assert!(session.runs("b"));

    session.ran("b", Status::Exited);
    let (request, body) = session.request_body();
    let said = texts((body.messages.iter()).map(|message| &**message));
    assert_eq!(said, ["go", "", "exit -1", "exit -1"]);

    let answered = Input::Replied {
        request,
        exchange: Box::new(answer("again")),
    };
    session.feed(answered);

    // The batch's last result asks for nothing, and a point before the
    // prompt asks for nothing either.
    rewind(&mut session, last);
    assert!(pending(&session).is_empty());
    placed(&session);

    rewind(&mut session, prompt);
    assert_eq!(context(&session), ["go"]);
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
