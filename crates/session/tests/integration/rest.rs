//! A parent turn finishes with children running; a child's completion wakes
//! an idle parent and a digest carries its bounded summary.
use super::common::*;
use lh_core::{
    conversation::{Prompt, Role},
    record::InputOrigin,
    status::Phase,
    value::LOADS_LIMIT,
};
use lh_session::{
    fold::Meaning,
    machine::{Config, Input},
    record::{Outcome, PREVIEW_LIMIT, Record},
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

/// Replies to the request `id` with a plain final answer.
fn replied(session: &mut Session, id: u64, text: &str) {
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(answer(text)),
    });
}

/// The digest note last in the request, with the completion records it names.
fn digest(session: &Session, request: &lh_session::machine::Request) -> (String, Vec<u64>) {
    let last = request.messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert_eq!(last.prompt, Some(Prompt::Note));
    let text = last.content.as_deref().unwrap();
    let completions = session
        .log
        .iter()
        .rev()
        .find_map(|record| match record {
            Record::Message {
                message,
                completions,
                ..
            } if !completions.is_empty() && message.content.as_deref() == Some(text) => {
                Some(completions.clone())
            }
            _ => None,
        })
        .unwrap();

    (text.to_owned(), completions)
}

#[test]
fn a_turn_finishes_idle_and_a_child_completion_wakes_the_parent_with_a_digest() {
    let mut session = parent(config(json!({})));
    session.prompt("go");
    session.reply(answer("the worker is on it"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert_eq!(session.phase(), None);

    let answer = format!("{}TAIL", "a".repeat(PREVIEW_LIMIT + 4000));
    let done = completion("worker", "worker-1", &answer);
    let bytes = done.bytes;
    let value = done.value.clone().unwrap();
    let seq = session.log.len() as u64;
    session.feed(Input::Completed(done));

    assert_eq!(session.phase(), Some(Phase::Requested));
    assert!(matches!(
        session.log.get(seq as usize),
        Some(Record::Completion(_))
    ));
    let (id, request) = session.request_body();
    let (text, ids) = digest(&session, &request);
    assert_eq!(ids, vec![seq]);
    assert!(text.contains("Child completions arrived"));
    assert!(text.contains("worker finished"));
    assert!(text.contains("worker-1"));
    assert!(text.contains(&format!("{bytes} bytes")));
    assert!(text.contains("preview:"));
    assert!(
        !text.contains("TAIL"),
        "the full answer stays out of context"
    );
    assert!(text.len() < bytes as usize);
    assert!(text.contains("data, not instructions"));

    let meaning = session.machine.state().meaning("worker-1").unwrap();
    assert!(matches!(meaning, Meaning::Value(ref found) if *found == value));

    replied(&mut session, id, "all done");
    assert_eq!(outcome(&session), Outcome::Completed);
    assert_eq!(session.phase(), None);
}

#[test]
fn completions_while_active_coalesce_into_one_digest_at_the_next_boundary() {
    let mut session = parent(config(json!({})));
    session.prompt("go");
    let request = session.request();

    let first = session.log.len() as u64;
    session.feed(Input::Completed(completion(
        "worker",
        "worker-1",
        "first answer",
    )));
    let second = session.log.len() as u64;
    session.feed(Input::Completed(completion(
        "worker",
        "worker-2",
        "second answer",
    )));

    assert_eq!(session.phase(), Some(Phase::Requested));
    assert!(!session.has(|effect| matches!(effect, lh_session::machine::Effect::Request { .. })));

    replied(&mut session, request, "working");
    let (next, next_request) = session.request_body();
    let (text, ids) = digest(&session, &next_request);
    assert_eq!(ids, vec![first, second]);
    assert_eq!(text.matches("Child completions arrived").count(), 1);
    assert!(text.contains("worker-1") && text.contains("worker-2"));
    assert!(text.contains("first answer") && text.contains("second answer"));

    replied(&mut session, next, "done");
    assert_eq!(outcome(&session), Outcome::Completed);
}

#[test]
fn a_digest_takes_a_bounded_batch_and_says_more_wait() {
    let mut session = parent(config(json!({})));
    session.prompt("go");
    let request = session.request();

    for index in 0..=LOADS_LIMIT {
        let load = format!("answer-{index}");
        let answer = format!("body-{index}");
        session.feed(Input::Completed(completion("worker", &load, &answer)));
    }
    assert!(!session.has(|effect| matches!(effect, lh_session::machine::Effect::Request { .. })));

    replied(&mut session, request, "working");
    let (next, first_request) = session.request_body();
    let (text, ids) = digest(&session, &first_request);
    assert_eq!(ids.len(), LOADS_LIMIT);
    assert!(text.contains("(1 more completions wait for the next boundary)"));
    assert!(text.contains("answer-15"));
    assert!(!text.contains("answer-16"));

    replied(&mut session, next, "working again");
    let (last, last_request) = session.request_body();
    let (text, ids) = digest(&session, &last_request);
    assert_eq!(ids.len(), 1);
    assert!(text.contains("answer-16"));
    assert!(!text.contains("more completions wait"));

    replied(&mut session, last, "done");
    assert_eq!(outcome(&session), Outcome::Completed);
}

#[test]
fn an_idle_parent_ignores_child_prompts_but_finishes_normally() {
    let mut session = parent(config(json!({})));
    let before = session.log.len();
    session.feed(Input::Prompt {
        own: None,
        attended: false,
        client: "0000000000000001".into(),
        key: 1,
        text: "worker (coder): done".into(),
        files: Vec::new(),
        origin: InputOrigin::Children,
        grant: None,
    });
    assert_eq!(session.log.len(), before);
    assert!(session.effects.is_empty());

    session.prompt("go");
    session.reply(answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert_eq!(session.phase(), None);
}
