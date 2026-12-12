//! A file a provider refuses is withheld from every request after it, and the
//! turn goes on: the session is not bricked by one bad encoder.
use super::common::*;
use lh_core::{
    conversation::{Call, Message, Role, Status, ToolResult},
    error::Error,
    media::{Kind, Media},
    policy::Action,
    record::{Attempt, Failure, Frame, InputOrigin, PolicyRecord},
};
use lh_session::{
    fold::State,
    history::{History, Kind as Node},
    machine::{Effect, Exchange, Input},
    record::{Done, Outcome, Record, Withheld},
};
use std::sync::Arc;

/// A file whose digest names it: `seed` is one hex digit.
fn image(seed: char) -> Media {
    Media {
        kind: Kind::Png,
        bytes: 1024,
        width: 480,
        height: 300,
        sha256: seed.to_string().repeat(64),
        name: Some(format!("{seed}.png")),
    }
}

/// A prompt with files, as a person sends one.
fn asked(session: &mut Session, text: &str, files: Vec<Media>) {
    session.keys += 1;
    session.feed(Input::Prompt {
        own: None,
        attended: false,
        client: CLIENT.into(),
        key: session.keys,
        text: text.into(),
        files,
        origin: InputOrigin::View,
        grant: None,
    });
}

/// The files the request out now carries, and what it says: what it takes
/// to answer it, without taking the request.
fn carried(session: &Session) -> (Vec<Media>, Vec<String>) {
    let request = session
        .effects
        .iter()
        .find_map(|effect| match effect {
            Effect::Request { request, .. } => Some(request),
            _ => None,
        })
        .expect("a request is out");
    let files: Vec<Media> = request
        .messages
        .iter()
        .flat_map(|message| message.files.clone())
        .collect();
    let said = request
        .messages
        .iter()
        .filter_map(|message| message.content.clone())
        .collect();

    (files, said)
}

fn withheld(session: &Session) -> Vec<Withheld> {
    session
        .log
        .iter()
        .filter_map(|record| match record {
            Record::Withheld(withheld) => Some(withheld.clone()),
            _ => None,
        })
        .collect()
}

/// How many requests went out since the last look.
fn asked_for(session: &mut Session) -> usize {
    let mut asked = 0;

    session.effects.retain(|effect| {
        let request = matches!(effect, Effect::Request { .. });
        asked += usize::from(request);
        !request
    });

    asked
}

/// The refusal a provider gives for a request carrying a file it will not
/// read: a status, and what it said.
fn refused() -> Exchange {
    super::common::failed(Error::PROVIDER_REJECTED, 400)
}

#[test]
fn a_refused_attachment_is_withheld_and_the_request_goes_once_more_without_it() {
    let mut session = Session::new(auto());
    let file = image('a');

    asked(&mut session, "look", vec![file.clone()]);
    let (files, _) = carried(&session);
    assert_eq!(files, vec![file.clone()]);
    session.reply(refused());

    // The log says which file, and what the provider said of it.
    let records = withheld(&session);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].files, vec![file.clone()]);
    assert!(records[0].detail.contains(Error::PROVIDER_REJECTED));

    // The same request goes again at once: no file, and the words where it
    // was.
    let (files, said) = carried(&session);
    assert!(files.is_empty());
    assert!(
        said.iter()
            .any(|text| text.contains(&file.withheld(&records[0].detail))),
        "{said:?}"
    );

    // A whole reply ends the turn, and the log folds as it was written.
    session.reply(answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(
        State::replay(&session.log)
            .unwrap()
            .withheld(&file.sha256)
            .is_some()
    );
}

#[test]
fn a_second_refusal_after_withholding_ends_the_turn_with_no_further_request() {
    let mut session = Session::new(auto());

    asked(&mut session, "look", vec![image('a')]);
    session.reply(refused());
    let (files, _) = carried(&session);
    assert!(files.is_empty());

    session.reply(refused());

    // Nothing carries a file now, so nothing is left to blame: the turn ends
    // as any refusal ends it, and no request follows.
    assert_eq!(asked_for(&mut session), 0);
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(withheld(&session).len(), 1);
    assert_eq!(
        State::replay(&session.log).unwrap().next(),
        session.log.len() as u64
    );
}

#[test]
fn a_refusal_with_no_new_file_withholds_nothing() {
    let mut session = Session::new(auto());
    let file = image('a');

    // The provider took this file once, so it cannot be what it refuses now.
    asked(&mut session, "look", vec![file.clone()]);
    let (files, _) = carried(&session);
    assert_eq!(files, vec![file.clone()]);
    session.reply(calls(&[("c1", "ls")]));
    session.ran("c1", Status::Exited);

    let (files, _) = carried(&session);
    assert_eq!(files, vec![file]);
    session.reply(refused());

    assert!(withheld(&session).is_empty());
    assert_eq!(asked_for(&mut session), 0);
    assert_eq!(outcome(&session), Outcome::Failed);
}

#[test]
fn a_file_an_earlier_request_carried_goes_again_while_a_new_one_is_withheld() {
    let mut session = Session::new(auto());
    let (old, new) = (image('a'), image('b'));

    asked(&mut session, "one", vec![old.clone()]);
    session.reply(answer("first"));
    assert_eq!(outcome(&session), Outcome::Completed);

    // A second turn carries both: the one it took, and one it has not seen.
    asked(&mut session, "two", vec![new.clone()]);
    let (files, _) = carried(&session);
    assert_eq!(files, vec![old.clone(), new.clone()]);
    session.reply(refused());

    let records = withheld(&session);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].files, vec![new]);
    let (files, _) = carried(&session);
    assert_eq!(files, vec![old]);
    session.reply(answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
}

/// The opening frame, as a session starts with one.
fn frame() -> Frame {
    opening()
        .into_iter()
        .find_map(|record| match record {
            Record::Frame(frame) => Some(frame),
            _ => None,
        })
        .expect("a session opens with a frame")
}

/// A session that a refusal bricked before this build existed: its last
/// request carried a picture, the provider refused it, and every request
/// since carries it again into the same refusal.
fn bricked() -> Vec<Record> {
    let file = image('c');
    let call = Call::shell("c1".into(), r#"{"command":"cat render.png"}"#.into());
    let asked = Message {
        tool_calls: vec![call],
        ..Message::text(Role::Assistant, String::new())
    };
    let mut shown = Message::tool(
        "c1".into(),
        ToolResult::new(Status::Exited),
        "exit 0\n\nattached: image/png 480x300".into(),
    );
    shown.files = vec![file];

    let mut log = opening();

    log.extend([
        Record::Started { turn: 1, at_ms: 2 },
        Record::Message {
            message: Box::new(Message::text(Role::User, "make a picture".into())),
            input: None,
        },
        Record::Message {
            message: Box::new(asked),
            input: None,
        },
        Record::Policy(PolicyRecord {
            tool_call_id: "c1".into(),
            command: Some("cat render.png".into()),
            mcp: None,
            agent: None,
            decision: Some(Action::Allow),
            layer: 0,
            rule: Some(1),
            why: None,
            approval: None,
            loads: Vec::new(),
        }),
        Record::Message {
            message: Box::new(shown),
            input: None,
        },
        Record::Attempt(Attempt {
            attempt: 1,
            http_status: 400,
            error: Some(Error::PROVIDER_REJECTED.into()),
            detail: Some("ProviderRejected · status 400 · invalid PNG image".into()),
            body_sha256: "0123456789abcdef".into(),
            ..Attempt::default()
        }),
        Record::Done(Done {
            turn: 1,
            outcome: Outcome::Failed,
            failure: Some(Failure {
                error: Some(Error::PROVIDER_REJECTED.into()),
                detail: Some("ProviderRejected · status 400 · invalid PNG image".into()),
                at: None,
            }),
            timing: Default::default(),
        }),
    ]);

    log
}

#[test]
fn a_session_a_refusal_bricked_goes_on_after_one_more_refusal() {
    let mut session = Session::resumed(auto(), bricked());

    asked(&mut session, "continue", Vec::new());
    // The picture is still in the context, so this request carries it, and
    // the provider refuses it as it did every request before.
    let (files, _) = carried(&session);
    assert_eq!(files.len(), 1);
    session.reply(refused());

    // The refusal is now a fact of the log, and the request goes again
    // without the picture: the session is not bricked any more.
    assert_eq!(withheld(&session).len(), 1);
    let (files, _) = carried(&session);
    assert!(files.is_empty());
    session.reply(answer("kept going"));
    assert_eq!(outcome(&session), Outcome::Completed);
    State::replay(&session.log).unwrap();
}

#[test]
fn another_endpoint_or_model_proves_nothing() {
    let file = image('d');
    let mut log = opening();

    log.extend([
        Record::Started { turn: 1, at_ms: 2 },
        Record::Message {
            message: Box::new(Message::text(Role::User, "look".into())),
            input: None,
        },
        // The file, carried by a request this model took.
        Record::Message {
            message: Box::new(Message {
                files: vec![file.clone()],
                ..Message::text(Role::User, "and this".into())
            }),
            input: None,
        },
        Record::Attempt(Attempt {
            attempt: 1,
            http_status: 200,
            body_sha256: "0123456789abcdef".into(),
            ..Attempt::default()
        }),
        Record::Done(Done {
            turn: 1,
            outcome: Outcome::Completed,
            failure: None,
            timing: Default::default(),
        }),
        // The same session, another model, which has read none of it.
        Record::Frame(Frame {
            model: "another".into(),
            ..frame()
        }),
    ]);

    let mut session = Session::resumed(auto(), log);

    asked(&mut session, "continue", Vec::new());
    let (files, _) = carried(&session);
    assert_eq!(files, vec![file.clone()]);
    session.reply(refused());

    let records = withheld(&session);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].files, vec![file]);
}

#[test]
fn history_says_which_files_were_withheld() {
    let mut session = Session::new(auto());
    let file = image('e');

    asked(&mut session, "look", vec![file.clone()]);
    session.reply(refused());
    session.reply(answer("done"));

    let records: Vec<Arc<Record>> = session.log.iter().cloned().map(Arc::new).collect();
    let history = History::of(0, &records);
    let mut found = Vec::new();

    fn walk(nodes: &[lh_session::history::Node], found: &mut Vec<String>) {
        for node in nodes {
            if let Node::Withheld(refused) = &node.kind {
                found.push(format!("{} : {}", refused.files.len(), refused.detail));
            }
            walk(&node.children, found);
        }
    }
    walk(history.nodes(), &mut found);

    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].starts_with('1'));
}
