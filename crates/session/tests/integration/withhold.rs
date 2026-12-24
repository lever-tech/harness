//! A file a provider refuses is withheld from the requests that follow it,
//! and the turn goes on: the session is not bricked by one bad encoder. The
//! request that carried it is no proof that the file was why it was refused,
//! so what the retry without it gets is what says so.
use super::common::*;
use lh_client::{
    history::{History, Kind as Node},
    record::{Done, Outcome, Record, Standing, Withheld},
};
use lh_core::time::Wall;
use lh_core::{
    conversation::{Assistant, Call, End, Message, ToolMessage, ToolResult, User},
    error::{Error, Fact},
    media::{Kind, Media},
    policy::Action,
    record::{Attempt, Failure, Frame, InputOrigin, PolicyRecord},
};
use lh_session::{
    fold::State,
    machine::{Effect, Exchange, Input},
};
use std::sync::Arc;

/// A file whose digest names it: `seed` is one hex digit.
fn image(seed: char) -> Media {
    Media::new(
        Kind::Png,
        1024,
        Some((480, 300)),
        lh_core::value::Id::try_from(seed.to_string().repeat(64)).unwrap(),
    )
    .unwrap()
    .named(format!("{seed}.png"))
    .unwrap()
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
        .flat_map(|message| message.files().to_vec())
        .collect();
    let said = request
        .messages
        .iter()
        .filter_map(|message| message.content().map(str::to_owned))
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

/// The last turn's end.
fn done(session: &Session) -> Done {
    (session.log.iter().rev())
        .find_map(|record| match record {
            Record::Done(done) => Some(done.clone()),
            _ => None,
        })
        .expect("a turn ended")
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

/// A request the provider refused with `status` and `detail`, as one that
/// would not read a file it carried does.
fn rejected(detail: &str) -> Exchange {
    let error = Error::new(Error::PROVIDER_REJECTED)
        .with(Fact::Status(400))
        .with(Fact::Detail("", detail.into()));

    exchange(Err(error), 400)
}

/// The refusal a provider gives for a request carrying a file it will not
/// read: a status, and what it said.
fn refused() -> Exchange {
    rejected("invalid PNG image")
}

/// What the provider said of the refusal, as the record holds it.
fn detail(session: &Session) -> String {
    withheld(session)[0].detail.clone()
}

/// The state the log folds to.
fn state(session: &Session) -> State {
    State::replay(&session.log).unwrap()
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
    // was. Nothing says yet whether the file was why it was refused.
    let (files, said) = carried(&session);
    assert!(files.is_empty());
    assert!(
        said.iter()
            .any(|text| text.contains(&file.withheld(&detail(&session), false))),
        "{said:?}"
    );

    // A whole reply ends the turn, and the log folds as it was written: the
    // retry without the file was taken, so the file stays withheld.
    session.reply(answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert_eq!(
        state(&session).withheld(file.id()).unwrap().standing,
        Standing::Accepted
    );
}

#[test]
fn a_refusal_the_retry_meets_too_releases_the_file_and_ends_the_turn() {
    let mut session = Session::new(auto());
    let file = image('b');

    // The request carries a file the provider has not read, and is refused
    // with an error that has nothing to do with it: the account is out of
    // credit, and this session has no way to know that.
    asked(&mut session, "look", vec![file.clone()]);
    let (files, _) = carried(&session);
    assert_eq!(files, vec![file.clone()]);
    session.reply(rejected("credit balance is too low"));

    // The files go again once, in a request that carries none of them.
    assert_eq!(withheld(&session).len(), 1);
    let (files, _) = carried(&session);
    assert!(files.is_empty());
    session.reply(rejected("credit balance is still too low"));

    // A second refusal of the same kind says the files were not the cause:
    // nothing more goes out, the turn ends with what the first request was
    // refused for, and the files are the log's no longer.
    assert_eq!(asked_for(&mut session), 0);
    assert_eq!(outcome(&session), Outcome::Failed);
    let failure = done(&session).failure.expect("a failure");
    let said = failure.detail.unwrap_or_default();
    assert!(said.contains("credit balance is too low"), "{said}");
    assert!(!said.contains("still"), "{said}");
    assert!(state(&session).withheld(file.id()).is_none());

    // Nothing holds the file back: the next turn's request carries it.
    asked(&mut session, "again", Vec::new());
    let (files, said) = carried(&session);
    assert_eq!(files, vec![file]);
    assert!(
        !said.iter().any(|text| text.contains("withheld")),
        "{said:?}"
    );
}

#[test]
fn a_withholding_the_retry_gets_past_stays_for_later_turns() {
    let mut session = Session::new(auto());
    let file = image('c');

    asked(&mut session, "look", vec![file.clone()]);
    session.reply(refused());
    session.reply(answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);

    // The next turn carries nothing again, and says what the retry proved.
    asked(&mut session, "again", Vec::new());
    let (files, said) = carried(&session);
    assert!(files.is_empty());
    assert!(
        said.iter()
            .any(|text| text.contains(&file.withheld(&detail(&session), true))),
        "{said:?}"
    );
    session.reply(answer("fine"));
    assert_eq!(outcome(&session), Outcome::Completed);
}

#[test]
fn a_refusal_with_no_new_file_withholds_nothing() {
    let mut session = Session::new(auto());
    let file = image('d');

    // The provider took this file once, so it cannot be what it refuses now.
    asked(&mut session, "look", vec![file.clone()]);
    let (files, _) = carried(&session);
    assert_eq!(files, vec![file.clone()]);
    session.reply(calls(&[("c1", "ls")]));
    session.ran("c1", End::exited(0));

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

#[test]
fn a_withholding_the_retry_got_past_is_no_word_on_a_later_refusal_of_the_turn() {
    let mut session = Session::new(auto());
    let (first, second) = (image('a'), image('b'));

    // The retry without the first file is taken, and the turn goes on.
    asked(&mut session, "look", vec![first]);
    session.reply(refused());
    session.reply(calls(&[("c1", "ls")]));

    // A prompt that came meanwhile brings a file of its own, and the next
    // request is refused for it.
    asked(&mut session, "and this", vec![second.clone()]);
    session.ran("c1", End::exited(0));
    let (files, _) = carried(&session);
    assert_eq!(files, vec![second.clone()]);
    session.reply(refused());

    // That refusal is the new file's to answer: the first one was settled
    // when its retry was taken, and ends no turn now.
    let records = withheld(&session);
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].files, vec![second]);
    let (files, _) = carried(&session);
    assert!(files.is_empty());

    session.reply(answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
}

#[test]
fn a_stop_that_meets_the_retry_says_nothing_about_the_file() {
    let mut session = Session::new(auto());
    let file = image('e');

    asked(&mut session, "look", vec![file.clone()]);
    session.reply(refused());

    // The user stops while the retry is out, and it is refused anyway: a
    // stop is no answer about the file, so the withholding stands.
    session.feed(Input::Stop);
    session.reply(rejected("invalid PNG image"));

    assert_eq!(asked_for(&mut session), 0);
    assert_eq!(outcome(&session), Outcome::Cancelled);
    let held = state(&session).withheld(file.id()).expect("still withheld");
    assert_eq!(held.standing, Standing::Past);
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

/// A log whose one turn carried a file, was refused it, and went on: the
/// retry without it was accepted.
fn withheld_and_taken(file: &Media) -> Vec<Record> {
    let mut log = opening();

    log.extend([
        Record::Started {
            turn: 1,
            at_ms: Wall::from_millis(2),
        },
        Record::Message {
            message: Box::new(Message::User(User {
                content: "look".into(),
                files: vec![file.clone()],
                own: None,
            })),
            input: None,
            completions: Vec::new(),
        },
        Record::Withheld(Withheld {
            files: vec![file.clone()],
            detail: "ProviderRejected · status 400 · invalid PNG image".into(),
        }),
        Record::Attempt(Attempt {
            attempt: 2,
            http_status: 200,
            body_sha256: "0123456789abcdef".into(),
            ..Attempt::default()
        }),
        Record::Done(Done {
            turn: 1,
            outcome: Outcome::Completed,
            failure: None,
            resets_ms: None,
            timing: Default::default(),
        }),
    ]);

    log
}

#[test]
fn another_model_sends_a_file_this_one_refused() {
    let file = image('f');
    let mut log = withheld_and_taken(&file);

    // A model that has read none of it may take what this one refused.
    log.push(Record::Frame(Frame {
        model: "another".into(),
        ..frame()
    }));

    let mut session = Session::resumed(auto(), log);

    asked(&mut session, "continue", Vec::new());
    let (files, said) = carried(&session);
    assert_eq!(files, vec![file]);
    assert!(
        !said.iter().any(|text| text.contains("withheld")),
        "{said:?}"
    );
}

#[test]
fn a_rewind_to_before_the_withholding_sends_the_file_again() {
    let mut session = Session::new(auto());
    let file = image('0');

    asked(&mut session, "look", vec![file.clone()]);
    session.reply(refused());
    session.reply(answer("seen"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(state(&session).withheld(file.id()).is_some());

    // Back to the message that carried it, before the request was refused:
    // what the log said after that is not true of the context any more.
    let at = session
        .log
        .iter()
        .position(|record| matches!(record, Record::Message { message, .. } if message.files() == [file.clone()]))
        .expect("the log holds the file") as u64;

    session.feed(Input::Rewind { to: at });
    assert!(matches!(session.effects.last(), Some(Effect::Sync)));
    assert!(state(&session).withheld(file.id()).is_none());

    asked(&mut session, "again", Vec::new());
    let (files, _) = carried(&session);
    assert_eq!(files, vec![file]);
}

#[test]
fn a_session_a_refusal_bricked_goes_on_after_one_more_refusal() {
    let file = image('c');
    let call = Call::shell("c1".into(), r#"{"command":"cat render.png"}"#.into());
    let reply = Message::Assistant(Assistant {
        tool_calls: vec![call],
        ..Assistant::text(String::new())
    });
    let shown = Message::Tool(ToolMessage {
        tool_call_id: "c1".into(),
        result: ToolResult::exited(0),
        content: "exit 0\n\nattached: image/png 480x300".into(),
        files: vec![file],
    });

    let mut log = opening();

    log.extend([
        Record::Started {
            turn: 1,
            at_ms: Wall::from_millis(2),
        },
        Record::Message {
            message: Box::new(Message::user("make a picture".into())),
            input: None,
            completions: Vec::new(),
        },
        Record::Message {
            message: Box::new(reply),
            input: None,
            completions: Vec::new(),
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
            completions: Vec::new(),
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
            resets_ms: None,
            timing: Default::default(),
        }),
    ]);

    let mut session = Session::resumed(auto(), log);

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
    state(&session);
}

#[test]
fn another_endpoint_or_model_proves_nothing() {
    let file = image('1');
    let mut log = opening();

    log.extend([
        Record::Started {
            turn: 1,
            at_ms: Wall::from_millis(2),
        },
        Record::Message {
            message: Box::new(Message::user("look".into())),
            input: None,
            completions: Vec::new(),
        },
        // The file, carried by a request this model took.
        Record::Message {
            message: Box::new(Message::User(User {
                content: "and this".into(),
                files: vec![file.clone()],
                own: None,
            })),
            input: None,
            completions: Vec::new(),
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
            resets_ms: None,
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
fn a_turn_a_crash_left_between_the_record_and_the_retry_lets_the_file_go() {
    let file = image('4');
    let mut log = opening();

    log.extend([
        Record::Started {
            turn: 1,
            at_ms: Wall::from_millis(2),
        },
        Record::Message {
            message: Box::new(Message::User(User {
                content: "look".into(),
                files: vec![file.clone()],
                own: None,
            })),
            input: None,
            completions: Vec::new(),
        },
        Record::Withheld(Withheld {
            files: vec![file.clone()],
            detail: "ProviderRejected · status 400 · invalid PNG image".into(),
        }),
        // And then nothing: the process that would have asked again is gone,
        // so no attempt says the media was the cause.
    ]);

    let mut session = Session::resumed(auto(), log);
    let effects = session.machine.recover(session.now());
    session.take(effects);

    // The turn ends as an interrupted one, and the file it never proved is
    // the provider's to refuse again.
    assert_eq!(outcome(&session), Outcome::Failed);
    assert!(state(&session).withheld(file.id()).is_none());

    asked(&mut session, "again", Vec::new());
    let (files, said) = carried(&session);
    assert_eq!(files, vec![file]);
    assert!(
        !said.iter().any(|text| text.contains("withheld")),
        "{said:?}"
    );
}

#[test]
fn a_request_that_failed_after_the_provider_took_it_proves_no_file() {
    let file = image('5');
    let mut log = opening();

    log.extend([
        Record::Started {
            turn: 1,
            at_ms: Wall::from_millis(2),
        },
        Record::Message {
            message: Box::new(Message::User(User {
                content: "look".into(),
                files: vec![file.clone()],
                own: None,
            })),
            input: None,
            completions: Vec::new(),
        },
        // A 2xx whose reply broke after the body was read: whatever the
        // status says, there is no answer the provider gave of this request.
        Record::Attempt(Attempt {
            attempt: 1,
            http_status: 200,
            error: Some(Error::INCOMPLETE_RESPONSE.into()),
            body_sha256: "0123456789abcdef".into(),
            ..Attempt::default()
        }),
    ]);

    // What a request proves and how an attempt judges a withholding are one
    // notion of accepted, so they agree about this one.
    let state = State::replay(&log).unwrap();

    assert_eq!(state.unproven(std::slice::from_ref(&file)), vec![file]);
    assert_eq!(
        Standing::of(Some(Error::INCOMPLETE_RESPONSE), 200),
        Standing::Past
    );
}

#[test]
fn history_says_which_files_were_withheld() {
    let mut session = Session::new(auto());
    let file = image('2');

    asked(&mut session, "look", vec![file.clone()]);
    session.reply(refused());
    session.reply(answer("done"));

    let records: Vec<Arc<Record>> = session.log.iter().cloned().map(Arc::new).collect();
    let history = History::of(0, &records);
    let mut found = Vec::new();

    fn walk(nodes: &[lh_client::history::Node], found: &mut Vec<(String, Option<Standing>)>) {
        for node in nodes {
            if let Node::Withheld(refused) = &node.kind {
                found.push((
                    format!("{} : {}", refused.files.len(), refused.detail),
                    Some(refused.standing),
                ));
            }
            walk(&node.children, found);
        }
    }
    walk(history.nodes(), &mut found);

    // The retry without the file was taken, and the row says so.
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].0.starts_with('1'));
    assert_eq!(found[0].1, Some(Standing::Accepted));
}

/// A row a history holds with no turn open: no log the machine writes has
/// one, since the fold refuses a `withheld` outside a turn, but a window is a
/// view of records and drops none for the shape it is in.
#[test]
fn history_keeps_a_row_with_no_turn_open_and_says_the_file_went_again() {
    let file = image('3');
    let detail = "ProviderRejected · status 400 · credit balance is too low";
    let log: Vec<Record> = (opening())
        .into_iter()
        .chain([
            Record::Started {
                turn: 1,
                at_ms: Wall::from_millis(2),
            },
            Record::Message {
                message: Box::new(Message::user("look".into())),
                input: None,
                completions: Vec::new(),
            },
            Record::Done(Done {
                turn: 1,
                outcome: Outcome::Completed,
                failure: None,
                resets_ms: None,
                timing: Default::default(),
            }),
            // A refusal written with no turn open is a row of its own.
            Record::Withheld(Withheld {
                files: vec![file.clone()],
                detail: detail.into(),
            }),
            Record::Attempt(Attempt {
                attempt: 2,
                http_status: 400,
                error: Some(Error::PROVIDER_REJECTED.into()),
                detail: Some(detail.into()),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            }),
        ])
        .collect();
    let at = log
        .iter()
        .position(|record| matches!(record, Record::Withheld(_)))
        .expect("the log holds it") as u64;
    let records: Vec<Arc<Record>> = log.into_iter().map(Arc::new).collect();

    let history = History::of(0, &records);
    let rows: Vec<_> = (history.nodes().iter())
        .filter_map(|node| match &node.kind {
            Node::Withheld(refused) => Some((node.id, refused.standing)),
            _ => None,
        })
        .collect();

    // Its own row, at the top, judged by the attempt that answered it.
    assert_eq!(rows.len(), 1, "{:?}", history.nodes().len());
    assert_eq!(rows[0].0.seq, at);
    assert_eq!(rows[0].1, Standing::Refused);

    // The timeline moved with it, so a rewind can stand there.
    let timeline = history.timeline();
    let points = timeline.points();
    assert!(
        points.iter().any(|point| point.to >= at),
        "{}",
        points.len()
    );
}
