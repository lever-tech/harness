//! A refresh: the context begun again from the record, with no request.
use super::common::*;
use lh_client::record::{Edit, EditKind, Entry, Outcome, Record, Source};
use lh_core::{
    compaction::{estimate, overhead},
    conversation::{Assistant, Call, End, Message},
    error::{Error, Fact},
    record::Purpose,
    status::Phase,
    usage::Usage,
};
use lh_session::{
    fold::State,
    machine::{Config, Effect, Exchange, Input},
};
use serde_json::json;

/// Refreshes at `threshold` tokens.
fn at(threshold: u64) -> Config {
    Config {
        compact_threshold: Some(threshold),
        ..auto()
    }
}

fn send(session: &mut Session, id: u64, exchange: Exchange) {
    session.feed(Input::Replied {
        request: id,
        exchange: Box::new(exchange),
    });
}

fn measured(mut exchange: Exchange, prompt_tokens: u64) -> Exchange {
    let usage = json!({"prompt_tokens": prompt_tokens, "completion_tokens": 7});

    exchange.usage = Some(serde_json::from_value::<Usage>(usage).unwrap());
    exchange
}

fn edits(session: &Session) -> Vec<&Edit> {
    let mut edits = Vec::new();

    for record in &session.log {
        if let Record::Edit(edit) = record {
            edits.push(edit);
        }
    }

    edits
}

/// What the context reads as: the text of each message, a note's too.
fn context(session: &Session) -> Vec<String> {
    said(
        session
            .machine
            .state()
            .context()
            .iter()
            .map(|slot| &*slot.message),
    )
}

fn said<'a>(messages: impl Iterator<Item = &'a Message>) -> Vec<String> {
    messages
        .map(|message| message.content().unwrap_or_default().to_owned())
        .collect()
}

fn note(entry: &Entry) -> &str {
    match entry {
        Entry::New(message) => match &**message {
            Message::Note(text) => text,
            other => panic!("a note: {other:?}"),
        },
        Entry::Keep(source) => panic!("a note: kept {source:?}"),
    }
}

/// A turn that is over: a request, and an answer of 33 KB.
fn history() -> Vec<Record> {
    let mut session = Session::new(auto());
    session.prompt("old request");
    session.reply(answer(&"old answer ".repeat(3000)));
    session.log
}

fn failure_error(session: &Session) -> Option<&str> {
    session.log.iter().rev().find_map(|record| match record {
        Record::Done(done) => done.failure.as_ref().and_then(|f| f.error.as_deref()),
        _ => None,
    })
}

#[test]
fn a_refresh_at_the_threshold_is_one_edit_and_no_request() {
    let mut session = Session::new(at(1000));
    session.prompt("task");
    // The context begins with the note of what the session works with.
    let told = context(&session)[0].clone();
    let prompt = session.machine.state().context()[1].source;
    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);

    let mut reply = Assistant::text("looking".into());
    reply.reasoning = Some("the file must be read first".into());
    reply.tool_calls = vec![Call::shell(
        "one".into(),
        r#"{"command":"echo hello"}"#.into(),
    )];
    send(&mut session, id, measured(super::common::said(reply), 999));
    assert!(edits(&session).is_empty());

    // The batch ends over the threshold: the next request is the reply's
    // again, and what it sends is the refreshed context.
    session.ran("one", End::exited(0));
    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    assert_eq!(session.phase(), Some(Phase::Requested));

    let all = edits(&session);
    let [edit] = all.as_slice() else {
        panic!("one edit: {all:?}")
    };
    assert_eq!(edit.kind, EditKind::Compaction);
    assert!(edit.frame.is_none());

    // What the session works with, where the conversation is, and the
    // newest messages as they were: here all there are.
    let [works, wrote, kept, reply, result] = edit.entries.as_slice() else {
        panic!("five entries: {:?}", edit.entries)
    };
    assert!(matches!([reply, result], [Entry::Keep(_), Entry::Keep(_)]));
    assert_eq!(note(works), told);
    assert_eq!(*kept, Entry::Keep(prompt));
    assert_eq!(
        note(wrote),
        "Context was refreshed while this task was in progress: the earlier messages are no \
         longer in view, but for the newest, which follow this note as they were, and the \
         workspace is as the work left it. They are read with a shell \
         call's `read` parameter, not as files: `/chat` is the conversation so far, cut to \
         fit; `/chat/1` is the turn in progress whole, with a line for each call, 1 so far; \
         a call's number is its output. The records say what was so when they were written: \
         check the workspace before relying on one."
    );

    // What it points at has the work.
    let turn = session.machine.state().chat(Some(1)).unwrap();
    assert!(turn.contains("   0  echo hello  → exit 0"), "{turn}");
    assert!(turn.contains("assistant: looking"), "{turn}");

    let sent = said(request.messages.iter().map(|message| &**message));
    assert_eq!(sent, context(&session));
    assert_eq!(sent.len(), 5);
    assert_eq!(sent[2], "task");
    assert_eq!(sent[3], "looking");

    // Nothing in the refreshed context is new work: the turn goes on.
    send(&mut session, id, answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert_eq!(edits(&session).len(), 1);
    assert!(session.log.iter().all(|record| !matches!(
        record,
        Record::Attempt(attempt) if attempt.purpose == Purpose::Summary
    )));

    // The log replays to the same context, and a rewind to the prompt has
    // the context that prompt had.
    let mut state = State::replay(&session.log).unwrap();
    assert_eq!(state.context().len(), 6);
    state.apply(&Record::Rewind { to: prompt.seq }).unwrap();
    assert_eq!(state.context().len(), 2);
    assert_eq!(state.context()[1].source, prompt);
    assert_eq!(state.note(), None);
}

#[test]
fn a_prompt_nothing_was_done_for_follows_a_note_of_no_task() {
    let mut session = Session::resumed(at(4000), history());
    session.prompt("continue");

    let all = edits(&session);
    let [edit] = all.as_slice() else {
        panic!("one edit: {all:?}")
    };
    let [_, wrote, _] = edit.entries.as_slice() else {
        panic!("three entries: {:?}", edit.entries)
    };
    let wrote = note(wrote);

    assert!(
        wrote.starts_with("Context was refreshed: the earlier messages"),
        "{wrote}"
    );
    assert!(!wrote.contains("in progress"), "{wrote}");
    assert!(!wrote.contains("old"), "{wrote}");
    assert_eq!(context(&session)[2], "continue");

    // The turn before it is where the note says, its answer cut.
    let chat = session.machine.state().chat(None).unwrap();
    assert!(
        chat.starts_with("[1] user: old request\n[1] assistant: old answer"),
        "{chat}"
    );
    assert!(chat.contains(" cut: /chat/1 …]"), "{chat}");
    assert!(chat.len() < 4000, "{}", chat.len());

    let (_, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
}

#[test]
fn a_refresh_nobody_waits_on_names_no_task_and_ends_its_turn() {
    let mut session = Session::resumed(auto(), history());
    assert!(session.machine.runtime().can_compact);
    session.feed(Input::Compact);

    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
    assert_eq!(outcome(&session), Outcome::Completed);
    assert_eq!(session.phase(), None);

    let all = edits(&session);
    let [edit] = all.as_slice() else {
        panic!("one edit: {all:?}")
    };
    let [_, settled] = edit.entries.as_slice() else {
        panic!("two notes: {:?}", edit.entries)
    };
    let settled = note(settled);

    assert!(
        settled.starts_with("Context was refreshed: the earlier messages"),
        "{settled}"
    );
    assert!(settled.contains("`/chat/N` is turn N whole"), "{settled}");
    assert!(!settled.contains("old request"), "{settled}");
    assert!(!settled.contains("in progress"), "{settled}");

    // Nothing is new since: a second has nothing to do, and the turn that
    // refreshed is no turn of the chat.
    assert!(!session.machine.runtime().can_compact);
    session.feed(Input::Compact);
    assert!(session.has(
        |effect| matches!(effect, Effect::Refused(error) if error.name() == "NothingToCompact")
    ));
    assert_eq!(session.machine.state().chat_turns(), [1]);

    // The next prompt follows the note.
    session.prompt("next");
    let (_, request) = session.request_body();
    assert_eq!(request.messages.len(), 3);
    assert_eq!(request.messages[2].content(), Some("next"));
}

#[test]
fn a_message_sent_while_working_is_the_one_kept() {
    let mut session = Session::new(at(1000));
    session.prompt("task");
    let (id, _) = session.request_body();
    session.prompt("also the tests");
    send(&mut session, id, measured(calls(&[("one", "make")]), 999));
    session.ran("one", End::exited(2));

    let all = edits(&session);
    let [edit] = all.as_slice() else {
        panic!("one edit: {all:?}")
    };
    let wrote = note(&edit.entries[1]);

    // The call was made before the message came, in the turn it joined:
    // the task in progress is that turn, and the message the last thing said.
    assert!(
        wrote.starts_with("Context was refreshed while this task was in progress"),
        "{wrote}"
    );
    assert!(
        wrote.contains(
            " `/chat/1` is the turn in progress whole, with a line for each call, 1 so far; "
        ),
        "{wrote}"
    );
    // Each message is there once, in the order they were.
    let context = context(&session);
    assert_eq!(edit.entries.len(), 6);
    assert_eq!([&context[2], &context[5]], ["task", "also the tests"]);

    let chat = session.machine.state().chat(None).unwrap();
    assert!(chat.starts_with("[1] user: task\n"), "{chat}");
}

/// A turn of calls, each giving `bytes` of output, until the refresh.
fn worked(cfg: Config, outputs: &[usize]) -> Session {
    let mut session = Session::new(cfg);
    session.prompt("task");

    for (index, bytes) in outputs.iter().enumerate() {
        let id = session.request();
        let call = format!("call-{index}");

        let mut reply = Assistant::text("x".repeat(*bytes));
        reply.tool_calls = vec![Call::shell(call.clone(), r#"{"command":"true"}"#.into())];
        send(&mut session, id, super::common::said(reply));
        session.ran(&call, End::exited(0));
    }

    session
}

/// How many messages the newest refresh kept as they were.
fn kept(session: &Session) -> usize {
    let edits = edits(session);
    let entries = &edits.last().expect("a refresh").entries;

    entries
        .iter()
        .filter(|entry| matches!(entry, Entry::Keep(_)))
        .count()
}

#[test]
fn a_refresh_keeps_the_newest_replies_whole_up_to_a_quarter_of_the_context() {
    let mut session = worked(at(20_000), &[6000; 10]);
    assert_eq!(edits(&session).len(), 1);

    // About 5,000 tokens of 20,000: two replies of 2,000, each with its
    // result, after the prompt they are for.
    assert_eq!(kept(&session), 1 + 2 * 2);
    let context = context(&session);
    assert_eq!(context[2], "task");
    assert!(context[1].contains("10 so far"), "{}", context[1]);

    // A second refresh leaves out what the first wrote, and says it anew.
    let id = session.request();
    session.feed(Input::Compact);
    send(&mut session, id, calls(&[("more", "make")]));
    session.ran("more", End::exited(0));
    assert_eq!(edits(&session).len(), 2);

    let notes = |slot: &&lh_session::fold::Slot| matches!(*slot.message, Message::Note(_));
    let context = session.machine.state().context();
    assert_eq!(context.iter().filter(notes).count(), 2);
    assert_eq!(
        context.iter().filter(|slot| slot.message.typed()).count(),
        1
    );
    assert_eq!(session.machine.state().note(), None);
}

#[test]
fn a_refresh_keeps_no_more_than_its_limit_however_large_the_context() {
    // 30,000 tokens at most, of 200,000: 14 replies of just over 2,000.
    let session = worked(at(200_000), &[6000; 100]);
    assert_eq!(edits(&session).len(), 1);
    assert_eq!(kept(&session), 1 + 14 * 2);
}

#[test]
fn a_newest_reply_too_large_to_keep_leaves_the_message_it_was_for() {
    let session = worked(at(20_000), &[6000, 60_000]);
    assert_eq!(edits(&session).len(), 1);

    // Nothing older is kept in its place: that would read as the newest.
    assert_eq!(kept(&session), 1);
    assert_eq!(context(&session).len(), 3);
    assert!(!context(&session)[1].contains("follow this note"));
}

#[test]
fn a_refresh_that_cannot_reach_the_threshold_waits_for_the_window() {
    // What a refresh keeps is over the threshold by itself: refreshing at
    // every step would leave out each batch as soon as it ended.
    let mut cfg = at(10);
    cfg.context_tokens = Some(3000);
    let mut session = Session::new(cfg);
    session.prompt("task");
    let (id, _) = session.request_body();
    send(&mut session, id, calls(&[("one", "echo hello")]));
    session.ran("one", End::exited(0));
    let (id, _) = session.request_body();
    assert!(edits(&session).is_empty());

    // The context no longer fits the window: the refresh is made once.
    let mut reply = Assistant::text("x".repeat(12_000));
    reply.tool_calls = vec![Call::shell("two".into(), r#"{"command":"true"}"#.into())];
    send(&mut session, id, super::common::said(reply));
    session.ran("two", End::exited(0));
    assert_eq!(edits(&session).len(), 1);

    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, id, calls(&[("three", "true")]));
    session.ran("three", End::exited(0));
    session.request_body();
    assert_eq!(edits(&session).len(), 1);
}

#[test]
fn a_refresh_that_would_not_fit_is_not_made() {
    let mut cfg = at(1);
    cfg.context_tokens = Some(100);
    let mut session = Session::resumed(cfg, history());
    let before = session.machine.state().context().len();
    session.prompt("continue");

    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(failure_error(&session), Some(Error::CONTEXT_TOO_LARGE));
    assert!(edits(&session).is_empty());
    assert_eq!(session.machine.state().context().len(), before + 1);
}

#[test]
fn queued_large_input_is_counted_before_the_next_request() {
    let mut session = Session::new(at(1000));
    session.prompt("task");
    session.prompt(&"more ".repeat(1000));
    session.reply(answer("first"));

    // The queued prompt is the message kept, whole.
    assert_eq!(edits(&session).len(), 0);
    let (_, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
}

fn provider_overflow() -> Exchange {
    let error = Error::new("ProviderError").with(Fact::Reason(
        "This model's maximum context length is exceeded".into(),
    ));

    Exchange {
        result: Err(error),
        ..failed("ProviderError", 400)
    }
}

#[test]
fn a_reply_the_provider_refuses_as_too_large_refreshes_once_and_is_asked_again() {
    let mut cfg = at(100_000);
    cfg.context_tokens = Some(200_000);

    for overflow in [failed("ContextLengthExceeded", 400), provider_overflow()] {
        let mut session = Session::resumed(cfg.clone(), history());
        session.prompt("continue");
        let (first, sent) = session.request_body();
        send(&mut session, first, overflow);
        assert_eq!(edits(&session).len(), 1);

        // No wait: the request goes at once, with less in it.
        let (retry, request) = session.request_body();
        assert_eq!(request.purpose, Purpose::Reply);
        assert!(estimate(&owned(&request.messages)) < estimate(&owned(&sent.messages)) / 4);
        send(&mut session, retry, answer("done"));
        assert_eq!(outcome(&session), Outcome::Completed);
    }

    // Refused again, nothing is left to leave out: the turn ends as the
    // request did.
    let mut session = Session::resumed(cfg.clone(), history());
    session.prompt("continue");
    session.reply(failed("ContextLengthExceeded", 400));
    session.reply(failed("ContextLengthExceeded", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(failure_error(&session), Some("ContextLengthExceeded"));
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));
    assert_eq!(edits(&session).len(), 1);

    // Without a threshold nothing refreshes unasked.
    cfg.compact_threshold = None;
    let mut session = Session::resumed(cfg, history());
    session.prompt("continue");
    session.reply(failed("ContextLengthExceeded", 400));
    assert_eq!(outcome(&session), Outcome::Failed);
    assert!(edits(&session).is_empty());
}

fn owned(messages: &[std::sync::Arc<Message>]) -> Vec<Message> {
    messages.iter().map(|message| (**message).clone()).collect()
}

#[test]
fn a_refresh_asked_for_while_busy_waits_for_the_step_and_a_stop_drops_it() {
    let mut session = Session::new(auto());
    session.prompt("task");
    let id = session.request();
    session.feed(Input::Compact);
    assert!(!session.has(|effect| matches!(effect, Effect::Refused(_))));
    assert!(session.machine.runtime().pending.compact);
    assert!(edits(&session).is_empty());

    // The batch ends: the refresh is made, then the reply is asked for.
    send(&mut session, id, calls(&[("one", "echo hello")]));
    assert!(edits(&session).is_empty());
    session.ran("one", End::exited(0));
    assert_eq!(edits(&session).len(), 1);
    assert!(!session.machine.runtime().pending.compact);
    let (_, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    assert_eq!(request.messages.len(), 3);

    let mut stopped = Session::new(auto());
    stopped.prompt("task");
    let id = stopped.request();
    stopped.feed(Input::Compact);
    stopped.feed(Input::Stop);
    assert_eq!(stopped.phase(), Some(Phase::Stopping));
    assert!(!stopped.machine.runtime().pending.compact);
    send(&mut stopped, id, cancelled("reply fragment"));
    assert_eq!(outcome(&stopped), Outcome::Cancelled);
    assert!(edits(&stopped).is_empty());
}

#[test]
fn a_refresh_asked_for_during_the_answer_is_made_before_the_turn_ends() {
    let mut session = Session::new(auto());
    session.prompt("task");
    let id = session.request();
    session.feed(Input::Compact);
    send(&mut session, id, answer("done"));

    assert_eq!(outcome(&session), Outcome::Completed);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));

    // The turn ended on its answer: no task is in progress.
    let all = edits(&session);
    let [edit] = all.as_slice() else {
        panic!("one edit: {all:?}")
    };
    assert_eq!(context(&session)[2..], ["done"]);
    assert!(!note(&edit.entries[1]).contains("in progress"));
    assert_eq!(
        session.machine.state().chat(None).unwrap(),
        "[1] user: task\n[1] assistant: done"
    );
}

#[test]
fn a_refresh_in_reply_backoff_is_made_at_once_and_the_reply_asked_again() {
    let mut session = Session::new(auto());
    session.prompt("retry me");
    session.reply(failed("HttpStatus", 503));
    assert_eq!(session.phase(), Some(Phase::Retrying));
    assert!(session.machine.runtime().can_compact);

    session.effects.clear();
    session.feed(Input::Compact);
    assert!(!session.machine.runtime().pending.compact);
    assert_eq!(edits(&session).len(), 1);

    let (id, request) = session.request_body();
    assert_eq!(request.purpose, Purpose::Reply);
    send(&mut session, id, answer("done"));
    assert_eq!(outcome(&session), Outcome::Completed);
}

#[test]
fn a_reply_that_broke_off_is_no_answer_to_settle_on() {
    let mut session = Session::new(auto());
    session.prompt("task");
    let id = session.request();
    session.feed(Input::Stop);
    send(&mut session, id, cancelled("the first half of"));
    assert_eq!(outcome(&session), Outcome::Cancelled);

    session.feed(Input::Compact);
    let all = edits(&session);
    let [edit] = all.as_slice() else {
        panic!("one edit: {all:?}")
    };

    // The prompt is kept: what was shown of the reply is work for it.
    assert_eq!(context(&session)[2..], ["task", "the first half of"]);
    let wrote = note(&edit.entries[1]);
    assert!(
        wrote.contains(
            " `/chat/1` is the turn in progress whole, with a line for each call, 0 so far; "
        ),
        "{wrote}"
    );
    let turn = session.machine.state().chat(Some(1)).unwrap();
    assert!(turn.contains("assistant: the first half of\n"), "{turn}");

    // And the turn can be gone on with.
    assert!(session.machine.runtime().can_continue);
}

#[test]
fn a_task_gone_on_with_in_a_later_turn_is_all_of_those_turns() {
    let mut session = Session::new(at(1000));
    session.prompt("task");
    let id = session.request();
    send(&mut session, id, calls(&[("one", "make")]));
    session.ran("one", End::exited(0));
    let id = session.request();
    session.feed(Input::Stop);
    send(&mut session, id, cancelled(""));
    assert_eq!(outcome(&session), Outcome::Cancelled);

    // Gone on with: a turn of its own, with no message of its own.
    session.feed(Input::Continue { attended: true });
    let id = session.request();
    send(
        &mut session,
        id,
        measured(calls(&[("two", "make test")]), 999),
    );
    session.ran("two", End::exited(0));

    let all = edits(&session);
    let [edit] = all.as_slice() else {
        panic!("one edit: {all:?}")
    };
    let wrote = note(&edit.entries[1]);

    assert!(
        wrote.contains(" `/chat/1` to `/chat/2` are the turns in progress whole, with a line for each call, 2 so far; "),
        "{wrote}"
    );
    assert_eq!(context(&session)[2], "task");
    assert_eq!(session.machine.state().chat_turns(), [1, 2]);
}

#[test]
fn the_chat_has_no_turn_a_rewind_left_behind() {
    let mut session = Session::new(auto());
    session.prompt("first");
    session.reply(answer("one"));
    let to = session.log.len() as u64 - 2;
    session.prompt("second");
    session.reply(answer("two"));
    assert_eq!(session.machine.state().chat_turns(), [1, 2]);

    session.feed(Input::Rewind { to });
    assert_eq!(session.machine.state().chat_turns(), [1]);
    assert_eq!(session.machine.state().chat(Some(2)), None);

    // A turn is numbered as the log numbers it, whatever was left behind.
    session.prompt("another");
    session.reply(answer("three"));
    assert_eq!(
        session.machine.state().chat(None).unwrap(),
        "[1] user: first\n[1] assistant: one\n\n[3] user: another\n[3] assistant: three"
    );
    let replayed = State::replay(&session.log).unwrap();
    assert_eq!(replayed.chat(None), session.machine.state().chat(None));
}

#[test]
fn the_chat_going_forward_has_every_turn_going_back_left() {
    let mut session = Session::new(auto());
    session.prompt("first");
    session.reply(answer("one"));
    let back = session.log.len() as u64 - 2;
    session.prompt("second");
    session.reply(answer("two"));
    let forward = session.log.len() as u64 - 1;
    let whole = session.machine.state().chat(None);

    for to in [back, forward, 0, forward] {
        session.feed(Input::Rewind { to });
    }

    assert_eq!(session.machine.state().chat(None), whole);
    assert_eq!(session.machine.state().chat_turns(), [1, 2]);
    let turn = session.machine.state().chat(Some(2)).unwrap();
    assert!(!turn.contains("rewound"), "{turn}");
}

#[test]
fn compact_refusals_echo_the_sender_without_logging_or_deduplication() {
    let mut session = Session::new(auto());
    let before = session.log.len();

    for _ in 0..2 {
        session.feed(Input::Compact);
    }

    let refused = |effect: &&Effect| matches!(effect, Effect::Refused(error) if error.name() == "NothingToCompact");
    assert_eq!(session.effects.iter().filter(refused).count(), 2);
    assert_eq!(session.log.len(), before);
    assert!(!session.machine.state().taken("control sender", 99));
}

#[test]
fn a_context_a_checkpoint_begins_is_sent_as_it_was_and_refreshed_like_any_other() {
    // A log from before: a model's summary, and the prompt it kept.
    let mut log = history();
    let state = State::replay(&log).unwrap();
    let prompt = state.context().iter().find(|slot| slot.message.typed());
    let kept: Source = prompt.unwrap().source;
    log.push(Record::Edit(Edit {
        kind: EditKind::Compaction,
        entries: vec![
            Entry::New(Box::new(Message::Checkpoint("what was done".into()))),
            Entry::Keep(kept),
        ],
        frame: None,
    }));

    let mut session = Session::resumed(auto(), log);
    // What the checkpoint kept is older than it: no new work.
    assert!(!session.machine.runtime().can_compact);

    session.prompt("go on");
    let (id, request) = session.request_body();
    assert_eq!(
        *request.messages[0],
        Message::Checkpoint("what was done".into())
    );
    send(&mut session, id, answer("gone on"));

    session.feed(Input::Compact);
    let checkpoint =
        |slot: &lh_session::fold::Slot| matches!(*slot.message, Message::Checkpoint(_));
    assert!(!session.machine.state().context().iter().any(checkpoint));
    // The record has every turn, whatever the context held.
    let chat = session.machine.state().chat(None).unwrap();
    assert!(chat.contains("[1] user: old request"), "{chat}");
    assert!(
        chat.contains("[2] user: go on\n[2] assistant: gone on"),
        "{chat}"
    );
}

#[test]
fn compaction_context_matches_estimate_and_overhead_across_measurement_and_resets() {
    let expected_context = |state: &State| -> u64 {
        let context = state.context();
        let measured = state.measured();
        let start = measured.map_or(0, |_| state.measured_len());
        let unmeasured: Vec<Message> = context[start..]
            .iter()
            .map(|slot| (*slot.message).clone())
            .collect();
        let additions = estimate(&unmeasured);

        let base = match measured {
            Some(usage) => usage.prompt_tokens,
            None => {
                let frame = state.frame().expect("frame present");
                estimate(&[frame.system()]).saturating_add(overhead(frame))
            }
        };

        base.saturating_add(additions)
    };

    let mut cfg = auto();
    cfg.compact_threshold = Some(100_000);
    let mut session = Session::new(cfg.clone());

    // Unmeasured: frame overhead + all context slots.
    session.prompt("first prompt");
    assert!(session.machine.state().measured().is_none());
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    // Measured reply: provider prompt_tokens + unmeasured assistant reply.
    let mut first_reply = answer("first answer");
    first_reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 500, "completion_tokens": 20
        }))
        .unwrap(),
    );
    session.reply(first_reply);
    assert_eq!(
        session.machine.state().measured().unwrap().prompt_tokens,
        500
    );
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    // Another prompt extends the unmeasured tail on top of the measured base.
    session.prompt("second prompt with extra words");
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );
    let mut second_reply = answer("second answer");
    second_reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 750, "completion_tokens": 30
        }))
        .unwrap(),
    );
    session.reply(second_reply);
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );
    let before_compact_seq = session.log.len() as u64 - 1;

    // The edit a refresh writes resets measurement to the unmeasured estimate.
    session.feed(Input::Compact);
    assert!(session.machine.state().measured().is_none());
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    // Re-measure, then Record::Rewind resets measurement.
    session.prompt("after compact");
    let mut third_reply = answer("third answer");
    third_reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 900, "completion_tokens": 15
        }))
        .unwrap(),
    );
    session.reply(third_reply);
    assert_eq!(
        session.machine.state().measured().unwrap().prompt_tokens,
        900
    );
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    session.feed(Input::Rewind {
        to: before_compact_seq,
    });
    assert!(session.machine.state().measured().is_none());
    assert_eq!(
        session.machine.compaction_context(),
        Some(expected_context(session.machine.state()))
    );

    // Record::Frame resets measurement and updates frame overhead.
    session.prompt("before frame");
    let mut fourth_reply = answer("fourth answer");
    fourth_reply.usage = Some(
        serde_json::from_value(json!({
            "prompt_tokens": 1100, "completion_tokens": 25
        }))
        .unwrap(),
    );
    session.reply(fourth_reply);
    assert_eq!(
        session.machine.state().measured().unwrap().prompt_tokens,
        1100
    );

    let mut log = session.log.clone();
    let mut updated_frame = session.machine.state().frame().unwrap().clone();
    updated_frame.instructions = "updated instructions with more tokens".into();
    updated_frame.tools.push(json!({
        "name": "extra_tool",
        "description": "extra tool definition for overhead"
    }));
    log.push(Record::Frame(updated_frame));

    let resumed = Session::resumed(cfg, log);
    assert!(resumed.machine.state().measured().is_none());
    assert_eq!(
        resumed.machine.compaction_context(),
        Some(expected_context(resumed.machine.state()))
    );
}
