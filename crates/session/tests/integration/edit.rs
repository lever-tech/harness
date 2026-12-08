//! Editing the active context in `$EDITOR` and applying it via `Input::Edit`.
use super::common::*;
use lh_core::conversation::{Message, Role};
use lh_session::{
    edit,
    machine::{Effect, Input},
    record::{Entry, Source},
};

fn context(session: &Session) -> Vec<String> {
    let slots = session.machine.state().context().iter();
    texts(slots.map(|slot| &*slot.message))
}

fn slots_of(session: &Session) -> Vec<(Source, Message)> {
    session
        .machine
        .state()
        .context()
        .iter()
        .map(|slot| (slot.source, (*slot.message).clone()))
        .collect()
}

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

#[test]
fn edit_replaces_and_removes_messages_through_render_and_parse() {
    let mut session = Session::new(auto());
    session.prompt("one");
    session.reply(answer("first"));
    session.prompt("two");
    session.reply(answer("second"));

    let base_seq = session.machine.state().next();
    let slots = slots_of(&session);
    let rendered = edit::render(&slots);
    let edited = rendered.replace("first", "first revised");
    let parsed = edit::parse(&edited, &slots).expect("valid edit");
    let entries = parsed.entries.expect("changed");

    session.feed(Input::Edit { base_seq, entries });
    assert_eq!(context(&session), ["one", "first revised", "two", "second"]);

    // Follow-up prompt uses the edited context.
    session.prompt("three");
    session.reply(answer("third"));
    assert_eq!(
        context(&session),
        ["one", "first revised", "two", "second", "three", "third"]
    );
}

#[test]
fn edit_refuses_stale_base_seq_and_busy_session() {
    let mut session = Session::new(auto());
    session.prompt("one");
    session.reply(answer("first"));

    let base_seq = session.machine.state().next();
    let slots = slots_of(&session);
    let entries = vec![Entry::New(Box::new(Message::text(
        Role::User,
        "replaced".into(),
    )))];

    // Stale base_seq is refused without mutating the log.
    let records = session.log.len();
    session.feed(Input::Edit {
        base_seq: base_seq.saturating_sub(1),
        entries: entries.clone(),
    });
    refused(&mut session, "SessionChanged", records);
    assert_eq!(context(&session), ["one", "first"]);

    // Busy session refuses edit.
    session.prompt("two");
    let busy_seq = session.machine.state().next();
    let busy_records = session.log.len();
    session.feed(Input::Edit {
        base_seq: busy_seq,
        entries,
    });
    refused(&mut session, "SessionBusy", busy_records);

    // Invalid entry (unknown source) is refused without mutating the log.
    session.reply(answer("second"));
    let idle_seq = session.machine.state().next();
    let idle_records = session.log.len();
    let bogus = vec![Entry::Keep(Source::record(idle_seq + 99))];
    session.feed(Input::Edit {
        base_seq: idle_seq,
        entries: bogus,
    });
    refused(&mut session, "InvalidRecord", idle_records);
    assert!(!slots.is_empty());
    assert_eq!(context(&session), ["one", "first", "two", "second"]);
}
