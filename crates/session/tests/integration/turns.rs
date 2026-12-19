//! Turns, driven by values: no thread, no sleep, no clock.
use super::common::*;
use lh_core::{
    conversation::{Message, Status, ToolResult},
    policy::{Action, Approval},
    record::InputOrigin,
    status::Phase,
};
use lh_session::{
    machine::{Config, Delta, Effect, Input, Live, Ruling},
    record::{Outcome, Record},
    retry::Budget,
};
use serde_json::json;

#[test]
fn a_prompt_is_answered() {
    let mut session = Session::new(auto());

    session.prompt("hello");
    assert_eq!(session.phase(), Some(Phase::Requested));

    session.pass(300);
    let request = session.request();
    session.feed(Input::Delta {
        request,
        delta: Delta::Reasoning("hm".into()),
    });
    assert_eq!(session.phase(), Some(Phase::Thinking));

    session.pass(200);
    session.feed(Input::Delta {
        request,
        delta: Delta::Text("hi".into()),
    });
    assert_eq!(session.phase(), Some(Phase::Generating));

    session.pass(100);
    session.feed(Input::Replied {
        request,
        exchange: Box::new(answer("hi")),
    });

    assert_eq!(
        session.kinds(),
        [
            "input",
            "started",
            "message:user",
            "attempt:200",
            "message:assistant",
            "done:completed"
        ]
    );
    assert_eq!(session.phase(), None);

    let Some(Record::Done(done)) = session.log.last() else {
        panic!("the turn ended");
    };
    assert_eq!(done.timing.total_ms, 600);
    assert_eq!(done.timing.by_phase[&Phase::Requested], 300);
    assert_eq!(done.timing.by_phase[&Phase::Thinking], 200);
    assert_eq!(done.timing.by_phase[&Phase::Generating], 100);
}

#[test]
fn a_transient_failure_is_retried_after_its_wait() {
    let mut session = Session::new(auto());

    session.prompt("try again");
    session.reply(failed("HttpStatus", 503));

    assert_eq!(session.phase(), Some(Phase::Retrying));
    let due = session.machine.deadline().expect("a retry is due");
    assert_eq!(due.since(session.now().at), 500);

    // Early ticks change nothing; the countdown is the status.
    session.pass(200);
    session.feed(Input::Tick);
    let status = session.machine.status(session.now().at).unwrap();
    assert_eq!(status.retry.unwrap().in_ms, 300);
    assert!(!session.has(|effect| matches!(effect, Effect::Request { .. })));

    session.pass(300);
    session.feed(Input::Tick);
    assert_eq!(session.phase(), Some(Phase::Requested));
    session.reply(answer("done"));

    assert_eq!(
        session.kinds(),
        [
            "input",
            "started",
            "message:user",
            "attempt:HttpStatus",
            "attempt:200",
            "message:assistant",
            "done:completed"
        ]
    );
}

#[test]
fn a_permanent_failure_fails_at_once_and_a_spent_budget_ends_the_retries() {
    let mut session = Session::new(auto());

    session.prompt("no");
    session.reply(failed("HttpStatus", 400));

    assert_eq!(session.kinds()[3..], ["attempt:HttpStatus", "done:failed"]);
    assert!(session.machine.deadline().is_none());

    let brief = Config {
        retry: Budget {
            elapsed_ms: 1_500,
            ..Budget::default()
        },
        ..auto()
    };
    let mut session = Session::new(brief);

    session.prompt("down");
    for wait in [500, 1_000] {
        session.reply(failed("IncompleteStream", 200));
        session.pass(wait);
        session.feed(Input::Tick);
    }
    session.reply(failed("IncompleteStream", 200));

    assert_eq!(outcome(&session), Outcome::Failed);
    assert_eq!(session.kinds().len(), 7, "three attempts, then done");
}

#[test]
fn a_call_runs_when_allowed_and_its_result_goes_back() {
    let mut session = Session::new(auto());

    session.prompt("list");
    session.reply(calls(&[("c1", "ls")]));

    assert!(session.runs("c1"));
    assert!(session.has(|effect| matches!(effect, Effect::Sync)));
    assert_eq!(session.phase(), Some(Phase::Tool));

    session.ran("c1", Status::Exited);
    session.reply(answer("two files"));

    assert_eq!(
        session.kinds(),
        [
            "input",
            "started",
            "message:user",
            "attempt:200",
            "message:assistant",
            "policy:allow",
            "message:tool:exited",
            "attempt:200",
            "message:assistant",
            "done:completed"
        ]
    );
}

#[test]
fn the_user_is_asked_and_may_decline() {
    let mut session = Session::new(config(json!({})));

    session.prompt("clean up");
    session.reply(calls(&[("c1", "rm -rf build")]));

    assert_eq!(session.phase(), Some(Phase::Approval));
    assert!(session.has(|effect| matches!(effect, Effect::Live(Live::Asked { .. }))));
    assert!(!session.runs("c1"));
    let asked = session.machine.asked().expect("a question is open");
    assert!(matches!(asked, Live::Asked { why, .. } if why == "no shell rule matches: ask"));

    session.feed(Input::Answer {
        call: "c1".into(),
        approval: Approval::Deny,
        note: None,
    });
    assert!(!session.runs("c1"));
    session.reply(answer("left it"));

    assert_eq!(
        session.kinds()[4..],
        [
            "message:assistant",
            "policy:ask",
            "message:tool:declined",
            "attempt:200",
            "message:assistant",
            "done:completed"
        ]
    );
}

#[test]
fn without_an_approver_the_turn_ends_at_the_first_call_that_asks() {
    let rules = json!({"shell": {"ls": "allow"}});
    let unattended = {
        let mut config = config(rules);
        config.grant.tree.attended = false;
        config
    };
    let mut session = Session::new(unattended);

    session.prompt("go");
    session.reply(calls(&[("c1", "ls"), ("c2", "make install"), ("c3", "ls")]));

    assert!(session.runs("c1"));
    assert!(session.machine.state().decision("c2").is_none());
    session.ran("c1", Status::Exited);
    assert_eq!(
        session.kinds()[4..],
        [
            "message:assistant",
            "policy:allow",
            "message:tool:exited",
            "policy:ask",
            "message:tool:approval_required",
            "message:tool:not_run",
            "done:approval_required"
        ]
    );
}

#[test]
fn a_policy_program_rules_before_each_call_runs() {
    let rules = json!({"shell": ["judge"]});
    let mut session = Session::new(config(rules));

    session.prompt("go");
    session.reply(calls(&[("c1", "ls"), ("c2", "id")]));

    let consulted =
        |effect: &Effect| matches!(effect, Effect::Consult { call, .. } if call == "c1");
    assert!(session.has(consulted));

    session.feed(Input::Ruled {
        call: "c1".into(),
        ruling: Ok(Ruling {
            action: Action::Allow,
            why: None,
        }),
    });
    assert!(session.runs("c1"));
    assert!(session.machine.state().decision("c2").is_none());
    session.ran("c1", Status::Exited);
    assert!(session.has(|effect| matches!(effect, Effect::Consult { call, .. } if call == "c2")));

    session.feed(Input::Ruled {
        call: "c2".into(),
        ruling: Ok(Ruling {
            action: Action::Deny,
            why: Some("not here".into()),
        }),
    });
    assert!(session.runs("c1"));

    assert_eq!(
        session.kinds()[5..],
        [
            "policy:allow",
            "message:tool:exited",
            "policy:deny",
            "message:tool:denied"
        ]
    );
}

#[test]
fn a_stop_while_the_reply_streams_keeps_what_was_shown() {
    let mut session = Session::new(auto());

    session.prompt("write");
    let request = session.request();
    session.feed(Input::Delta {
        request,
        delta: Delta::Text("Once".into()),
    });

    session.feed(Input::Stop);
    assert_eq!(session.phase(), Some(Phase::Stopping));
    assert!(session.has(|effect| matches!(effect, Effect::Abort { id } if *id == request)));

    session.feed(Input::Replied {
        request,
        exchange: Box::new(cancelled("Once")),
    });

    assert_eq!(
        session.kinds()[3..],
        ["attempt:Cancelled", "message:assistant", "done:cancelled"]
    );
}

#[test]
fn a_stop_ends_the_turn_from_every_stage() {
    // Waiting for a retry: at once.
    let mut session = Session::new(auto());
    session.prompt("p");
    session.reply(failed("HttpStatus", 503));
    session.feed(Input::Stop);
    assert_eq!(outcome(&session), Outcome::Cancelled);

    // Waiting for the user: at once, and the call did not run.
    let mut session = Session::new(config(json!({})));
    session.prompt("p");
    session.reply(calls(&[("c1", "ls")]));
    session.feed(Input::Stop);
    assert_eq!(
        session.kinds()[5..],
        ["policy:ask", "message:tool:not_run", "done:cancelled"]
    );

    // A call runs: it is killed, and the rest of the batch does not start.
    let mut session = Session::new(auto());
    session.prompt("p");
    session.reply(calls(&[("c1", "sleep 9"), ("c2", "ls")]));
    session.feed(Input::Stop);
    assert!(session.has(|effect| matches!(effect, Effect::Kill { call } if call == "c1")));
    assert_eq!(session.phase(), Some(Phase::Stopping));
    session.ran("c1", Status::Cancelled);
    assert_eq!(
        session.kinds()[6..],
        [
            "message:tool:cancelled",
            "message:tool:not_run",
            "done:cancelled"
        ]
    );

    // A program rules: its ruling comes, and nothing runs.
    let rules = json!({"shell": ["judge"]});
    let mut session = Session::new(config(rules));
    session.prompt("p");
    session.reply(calls(&[("c1", "ls")]));
    session.feed(Input::Stop);
    assert!(
        session.machine.state().turn().is_some(),
        "the ruling is awaited"
    );
    session.feed(Input::Ruled {
        call: "c1".into(),
        ruling: Ok(Ruling {
            action: Action::Allow,
            why: None,
        }),
    });
    assert!(!session.runs("c1"));
    assert_eq!(
        session.kinds()[5..],
        ["message:tool:not_run", "done:cancelled"]
    );
}

#[test]
fn a_prompt_sent_meanwhile_joins_the_turn_at_its_next_step() {
    let mut session = Session::new(auto());

    session.prompt("build");
    session.reply(calls(&[("c1", "make")]));

    // While the call runs.
    session.prompt("and test");
    assert_eq!(session.machine.state().queue().len(), 1);
    session.ran("c1", Status::Exited);

    // While the answer streams: the turn goes on instead of ending.
    session.prompt("then stop");
    session.reply(answer("built and tested"));
    session.reply(answer("stopped"));

    assert_eq!(
        session.kinds()[5..],
        [
            "policy:allow",
            "input",
            "message:tool:exited",
            "message:user",
            "input",
            "attempt:200",
            "message:assistant",
            "message:user",
            "attempt:200",
            "message:assistant",
            "done:completed"
        ]
    );
}

#[test]
fn a_stopped_turn_gives_queued_prompts_back_and_a_prompt_is_taken_once() {
    let mut session = Session::new(auto());

    session.prompt("first");
    session.prompt("second");

    // The same prompt again, as a client resends after a lost connection.
    session.feed(Input::Prompt {
        own: None,
        attended: false,
        client: CLIENT.into(),
        key: 2,
        text: "second".into(),
        files: Vec::new(),
        origin: InputOrigin::View,
        grant: None,
    });
    assert_eq!(session.machine.state().queue().len(), 1);

    session.feed(Input::Stop);
    session.reply(cancelled(""));

    assert_eq!(
        session.kinds(),
        [
            "input",
            "started",
            "message:user",
            "input",
            "attempt:Cancelled",
            "done:cancelled",
            "withdrawn"
        ]
    );

    // A prompt the session cannot take is the sender's to hear of.
    session.prompt("");
    assert!(session.has(|effect| matches!(effect, Effect::Refused { .. })));
    assert!(session.machine.fault().is_none());
}

/// A prompt taken back after the turn took it takes nothing away: a withdraw
/// names what still waits, and a view that shows an old queue must end no
/// turn by it. The turn ends by the stop, whoever sends it.
#[test]
fn a_prompt_taken_back_after_its_turn_took_it_takes_nothing_away() {
    let mut session = Session::new(auto());

    session.prompt("task");
    let request = session.request();
    session.effects.clear();

    // The turn took the prompt: no queue holds it, and the view that still
    // names it ends nothing.
    session.feed(Input::Withdraw { inputs: vec![1] });
    assert!(
        !session.has(|effect| matches!(effect, Effect::Abort { .. })),
        "a stale view's withdraw ends no turn"
    );
    assert!(
        !session.has(|effect| matches!(effect, Effect::Append(record) if matches!(**record, Record::Withdrawn { .. }))),
        "nothing of it waits, so nothing is withdrawn"
    );
    assert!(
        session.machine.status(session.now().at).is_some(),
        "the turn is still the session's to end"
    );

    // The stop is what ends it, and the request it began is aborted.
    session.feed(Input::Stop);
    assert!(
        session.has(|effect| matches!(effect, Effect::Abort { id } if *id == request)),
        "the request the turn began is aborted"
    );

    session.feed(Input::Replied {
        request,
        exchange: Box::new(cancelled("")),
    });
    assert_eq!(
        session.kinds().last().map(String::as_str),
        Some("done:cancelled")
    );

    // A prompt no turn took is nothing to take back, and takes nothing away.
    let mut session = Session::new(auto());
    session.prompt("task");
    session.feed(Input::Withdraw { inputs: vec![7] });
    assert!(!session.has(|effect| matches!(effect, Effect::Abort { .. })));
    assert!(session.machine.status(session.now().at).is_some());
}

#[test]
fn a_log_cut_anywhere_recovers_to_a_context_a_request_can_send() {
    let mut whole = Session::new(auto());

    whole.prompt("go");
    whole.reply(calls(&[("c1", "ls"), ("c2", "id")]));
    whole.ran("c1", Status::Exited);
    whole.ran("c2", Status::Exited);
    whole.reply(answer("done"));

    for cut in 2..=whole.log.len() {
        let prefix = whole.log[..cut].to_vec();
        let mut session = Session::resumed(auto(), prefix);

        let effects = session.machine.recover(session.now());
        session.take(effects);

        assert!(
            session.machine.state().open_calls().is_empty(),
            "cut at {cut}: no call stays open"
        );

        // And the session works: a prompt that waited starts its turn, and
        // the next one is answered.
        session.prompt("again");
        while session.has(|effect| matches!(effect, Effect::Request { .. })) {
            session.reply(answer("ok"));
        }

        let state = session.machine.state();
        assert!(
            state.turn().is_none() && state.queue().is_empty(),
            "cut at {cut}"
        );
        assert_eq!(outcome(&session), Outcome::Completed, "cut at {cut}");
    }

    // Decisions are on disk before a call starts, and calls run in order:
    // only the first allowed call may have run, and its result says so.
    // The log holds the opening, the prompt, the turn's start and its note,
    // the prompt as a message, an attempt and the reply that calls: nine.
    let kinds = |cut: usize| {
        let mut session = Session::resumed(auto(), whole.log[..cut].to_vec());
        let effects = session.machine.recover(session.now());
        session.take(effects);

        session.kinds()[5..].to_vec()
    };

    assert_eq!(
        kinds(9),
        [
            "message:tool:not_run",
            "message:tool:not_run",
            "done:failed"
        ],
        "nothing was decided"
    );
    assert_eq!(
        kinds(10),
        [
            "policy:allow",
            "message:tool:interrupted",
            "message:tool:not_run",
            "done:failed"
        ],
        "the first call was let through"
    );
    assert_eq!(
        kinds(11),
        [
            "policy:allow",
            "message:tool:exited",
            "message:tool:not_run",
            "done:failed"
        ],
        "the first result is durable but the second call is undecided"
    );
    assert_eq!(
        kinds(12),
        [
            "policy:allow",
            "message:tool:exited",
            "policy:allow",
            "message:tool:interrupted",
            "done:failed"
        ],
        "the first call ended, the second was let through"
    );
}

#[test]
fn what_its_sender_wrote_of_a_prompt_is_kept_with_it() {
    let mut session = Session::new(auto());
    let sent = |key, text: &str, own| Input::Prompt {
        own,
        attended: false,
        client: CLIENT.into(),
        key,
        text: text.into(),
        files: Vec::new(),
        origin: InputOrigin::View,
        grant: None,
    };

    // Files follow what the person wrote: the model reads all of it.
    session.feed(sent(1, "é\n\nfile", Some(2)));
    let (_, request) = session.request_body();
    let read = request.messages.last().unwrap();
    assert_eq!(read.content.as_deref(), Some("é\n\nfile"));

    let kept: Vec<_> = (session.log.iter())
        .filter_map(|record| match record {
            Record::Input(input) => Some(input.own),
            Record::Message { message, .. } if message.typed() => Some(message.own),
            _ => None,
        })
        .collect();
    assert_eq!(kept, [Some(2), Some(2)]);
    assert_eq!(Message::written("é\n\nfile", Some(2)), "é");

    // What is no place in the text is no part of it.
    session.feed(sent(2, "é\n\nfile", Some(1)));
    assert!(session.has(|effect| matches!(effect, Effect::Refused { .. })));
    session.feed(sent(3, "short", Some(6)));
    assert_eq!(session.machine.state().queue().len(), 0);
    assert_eq!(Message::written("short", Some(6)), "short");

    // The log reads back as the session it was.
    let resumed = Session::resumed(auto(), session.log.clone());
    assert_eq!(resumed.machine.state().turns(), 1);
}

#[test]
fn input_files_are_delivered_and_bounded_by_files_limit() {
    use lh_core::media::{FILES_LIMIT, Kind, Media};

    let file = |index: usize| {
        Media::new(
            Kind::Png,
            64,
            Some((1, 1)),
            lh_core::value::Id::try_from(format!("{index:064x}")).unwrap(),
        )
        .unwrap()
        .named(format!("img-{index}.png"))
        .unwrap()
    };

    // At the limit: accepted and delivered onto the user message.
    let mut session = Session::new(Config::default());
    let at_limit: Vec<Media> = (0..FILES_LIMIT).map(file).collect();
    session.feed(Input::Prompt {
        attended: false,
        client: CLIENT.into(),
        key: 1,
        text: "look".into(),
        own: None,
        files: at_limit.clone(),
        origin: InputOrigin::View,
        grant: None,
    });
    assert!(
        !session.has(|effect| matches!(effect, Effect::Refused { .. })),
        "FILES_LIMIT files should be accepted"
    );
    let delivered = session
        .log
        .iter()
        .find_map(|record| match record {
            Record::Message {
                message,
                input: Some(1),
                completions: _,
            } => Some(message.files.clone()),
            _ => None,
        })
        .expect("user message delivered");
    assert_eq!(delivered, at_limit);
    assert!(lh_session::fold::State::replay(&session.log).is_ok());

    // Over the limit: refused cleanly, nothing written to the log.
    let mut session = Session::new(Config::default());
    let over_limit: Vec<Media> = (0..=FILES_LIMIT).map(file).collect();
    session.feed(Input::Prompt {
        attended: false,
        client: CLIENT.into(),
        key: 1,
        text: "too many".into(),
        own: None,
        files: over_limit,
        origin: InputOrigin::View,
        grant: None,
    });
    assert!(session.has(|effect| matches!(effect, Effect::Refused(_))));
    assert!(!session.log.iter().any(|r| matches!(r, Record::Input(_))));
}

#[test]
fn gemini_broken_streams_keep_shown_output_and_go_on_from_it() {
    use lh_core::conversation::Role;
    use lh_session::machine::Exchange;

    let gemini = || {
        let mut log = opening();
        if let Record::Frame(frame) = &mut log[1] {
            frame.endpoint =
                "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".into();
        }
        Session::resumed(auto(), log)
    };

    // A reasoning-only timeout and a partial-text truncation both keep what
    // was shown, and the retry goes on from it with a note, so it never
    // ends with a model turn.
    for (error, delta, content, reasoning) in [
        (
            "RequestTimeout",
            Delta::Reasoning("thinking".into()),
            "",
            "thinking",
        ),
        ("IncompleteStream", Delta::Text("half".into()), "half", ""),
    ] {
        let mut session = gemini();
        session.prompt("go");

        let (request, first) = session.request_body();
        let first_len = first.messages.len();
        session.feed(Input::Delta { request, delta });
        session.effects.clear();
        session.feed(Input::Replied {
            request,
            exchange: Box::new(Exchange {
                content: content.into(),
                reasoning: reasoning.into(),
                ..failed(error, 200)
            }),
        });

        assert!(
            !session.has(|effect| matches!(effect, Effect::Live(Live::Dropped))),
            "{error}: shown output is kept, not dropped"
        );
        assert!(
            session.kinds().contains(&"message:assistant".to_owned()),
            "{error}: shown output is kept as a partial reply"
        );

        let wait = session
            .machine
            .deadline()
            .expect("retry scheduled")
            .since(session.now().at);
        session.pass(wait);
        session.effects.clear();
        session.feed(Input::Tick);

        let (second_id, second) = session.request_body();
        // The partial reply, then the note.
        assert_eq!(second.messages.len(), first_len + 2, "{error}");
        let partial = &second.messages[first_len];
        assert_eq!(partial.role, Role::Assistant, "{error}");
        assert_eq!(partial.content.as_deref().unwrap_or(""), content, "{error}");
        assert_eq!(
            partial.reasoning.as_deref().unwrap_or(""),
            reasoning,
            "{error}"
        );
        let last = second.messages.last().unwrap();
        assert_eq!(
            last.role,
            Role::User,
            "{error}: retry must not end with an assistant turn"
        );
        assert_eq!(
            last.prompt,
            Some(lh_core::conversation::Prompt::Note),
            "{error}"
        );

        session.feed(Input::Replied {
            request: second_id,
            exchange: Box::new(answer("done")),
        });
        assert_eq!(outcome(&session), Outcome::Completed);
        assert!(lh_session::fold::State::replay(&session.log).is_ok());
    }

    // Cancelling while only reasoning streamed keeps that reasoning.
    let mut session = gemini();
    session.prompt("think");
    let request = session.request();
    session.feed(Input::Delta {
        request,
        delta: Delta::Reasoning("half thought".into()),
    });
    session.feed(Input::Stop);
    session.feed(Input::Replied {
        request,
        exchange: Box::new(Exchange {
            reasoning: "half thought".into(),
            ..cancelled("")
        }),
    });
    assert_eq!(outcome(&session), Outcome::Cancelled);
    let thought = session.log.iter().find_map(|record| match record {
        Record::Message { message, .. } if message.role == Role::Assistant => Some(message),
        _ => None,
    });
    let thought = thought.expect("shown reasoning kept on cancel");
    assert_eq!(thought.content, None);
    assert_eq!(thought.reasoning.as_deref(), Some("half thought"));

    // Cancelling after answer text streamed keeps the text and the reasoning.
    let mut session = gemini();
    session.prompt("write");
    let request = session.request();
    session.feed(Input::Delta {
        request,
        delta: Delta::Reasoning("thought".into()),
    });
    session.feed(Input::Delta {
        request,
        delta: Delta::Text("Once".into()),
    });
    session.feed(Input::Stop);
    session.feed(Input::Replied {
        request,
        exchange: Box::new(Exchange {
            reasoning: "thought".into(),
            ..cancelled("Once")
        }),
    });
    assert_eq!(outcome(&session), Outcome::Cancelled);
    let kept = session
        .log
        .iter()
        .find_map(|record| match record {
            Record::Message { message, .. } if message.role == Role::Assistant => Some(message),
            _ => None,
        })
        .expect("shown text kept on cancel");
    assert_eq!(kept.content.as_deref(), Some("Once"));
    assert_eq!(kept.reasoning.as_deref(), Some("thought"));
    assert!(lh_session::fold::State::replay(&session.log).is_ok());
}

#[test]
fn steer_interrupts_active_step_and_delivers_queued_prompt_immediately() {
    use lh_core::conversation::Status;
    use lh_session::machine::{Exchange, Live};

    // 1. Steer during in-flight request with streamed thinking only: keeps the
    //    thinking and sends the queued prompt right after it, with no note.
    let mut session = Session::new(auto());
    session.prompt("first");
    let first_req = session.request();
    session.feed(Input::Delta {
        request: first_req,
        delta: Delta::Reasoning("thinking...".into()),
    });
    session.prompt("override now");
    assert_eq!(session.machine.state().queue().len(), 1);

    session.effects.clear();
    session.feed(Input::Steer);
    assert!(session.has(|e| matches!(e, Effect::Abort { id } if *id == first_req)));

    session.effects.clear();
    session.feed(Input::Replied {
        request: first_req,
        exchange: Box::new(Exchange {
            reasoning: "thinking...".into(),
            ..cancelled("")
        }),
    });
    assert!(!session.has(|e| matches!(e, Effect::Live(Live::Dropped))));
    assert!(!session.machine.is_idle());
    assert!(session.machine.state().queue().is_empty());
    let (second_req, request) = session.request_body();
    let said = &request.messages;
    let thought = &said[said.len() - 2];
    assert_eq!(thought.reasoning.as_deref(), Some("thinking..."));
    assert_eq!(
        said.last().unwrap().content.as_deref(),
        Some("override now")
    );
    assert_eq!(said.last().unwrap().prompt, None);

    // 2. Steer with empty queue is a no-op (does not abort the active request).
    session.effects.clear();
    session.feed(Input::Steer);
    assert!(session.effects.is_empty());

    // 3. Steer during running tool calls kills the running call, marks remaining
    //    calls NotRun, and sends the queued prompt immediately.
    session.feed(Input::Replied {
        request: second_req,
        exchange: Box::new(calls(&[("c1", "sleep 99"), ("c2", "echo after")])),
    });
    session.prompt("skip tools");
    session.effects.clear();
    session.feed(Input::Steer);
    assert!(session.has(|e| matches!(e, Effect::Kill { call } if call == "c1")));

    session.effects.clear();
    session.ran("c1", Status::Cancelled);
    assert!(session.machine.state().queue().is_empty());
    let (third_req, request) = session.request_body();
    assert!(
        request
            .messages
            .iter()
            .any(|msg| msg.content.as_deref() == Some("skip tools"))
    );

    // 4. Steer during backoff skips waiting and delivers queued prompt right away.
    session.feed(Input::Replied {
        request: third_req,
        exchange: Box::new(failed("HttpStatus", 503)),
    });
    session.prompt("now please");
    session.effects.clear();
    session.feed(Input::Steer);
    let (fourth_req, request) = session.request_body();
    assert!(
        request
            .messages
            .iter()
            .any(|msg| msg.content.as_deref() == Some("now please"))
    );

    // 5. Stop after Steer upgrades to full cancellation.
    session.prompt("will be withdrawn");
    session.feed(Input::Steer);
    session.effects.clear();
    session.feed(Input::Stop);
    assert!(
        !session.has(|e| matches!(e, Effect::Abort { .. })),
        "Steer already aborted the request"
    );
    session.feed(Input::Replied {
        request: fourth_req,
        exchange: Box::new(cancelled("")),
    });
    assert_eq!(outcome(&session), Outcome::Cancelled);
    assert!(session.machine.is_idle());
    assert!(lh_session::fold::State::replay(&session.log).is_ok());
}

/// A machine that cannot go on ends the turn it caught, as any turn that
/// fails ends: the log says so before the fault is told, so the history has
/// the turn's end to show and the views hear the fault after it.
#[test]
fn a_fault_ends_the_turn_it_caught_as_failed() {
    let mut session = Session::new(auto());

    session.prompt("run it");
    session.reply(calls(&[("c1", "echo one")]));
    assert!(session.runs("c1"));

    // A second prompt waits: a turn that fails takes no follow-up, and what
    // waited is given back to whoever sent it.
    session.prompt("after");
    assert!(!session.machine.state().queue().is_empty());

    // The host answers with a result for a call this reply never made: a
    // state the machine cannot explain, with one turn open.
    let stray = Message::tool("c9".into(), ToolResult::new(Status::Exited), "ok".into());
    let effects = session.machine.handle(
        Input::Ran {
            call: "c1".into(),
            ran: Ok(Box::new(stray)),
        },
        session.now(),
    );
    let fault = session.ended(effects).expect("the machine faulted");
    assert_eq!(fault.name(), "InvalidTranscript");

    // The turn ended as failed, and gave up what waited, as a stopped turn
    // does.
    let kinds = session.kinds();
    assert_eq!(
        kinds[kinds.len() - 2..],
        ["done:failed".to_owned(), "withdrawn".to_owned()]
    );
    let done = session.log.iter().rev().find_map(|record| match record {
        Record::Done(done) => Some(done),
        _ => None,
    });
    let done = done.expect("the turn ended");
    assert_eq!(done.outcome, Outcome::Failed);
    assert_eq!(
        done.failure
            .as_ref()
            .and_then(|failure| failure.error.as_deref()),
        Some("InvalidTranscript")
    );

    // Its record was asked for before the fault was, so the daemon writes it
    // before it publishes either.
    let tail: Vec<String> = (session.effects.iter().rev().take(3).rev())
        .filter_map(|effect| match effect {
            Effect::Append(record) => Some(kind(record)),
            Effect::Fault(_) => Some("fault".into()),
            _ => None,
        })
        .collect();
    assert_eq!(tail, ["done:failed", "withdrawn", "fault"]);

    // A faulted machine takes no more input: the log is whole up to the
    // last record, and the session's next owner goes on from it.
    assert!(session.machine.fault().is_some());
    let effects = session.machine.handle(Input::Tick, session.now());
    assert!(effects.is_empty(), "a faulted machine takes no input");
    assert!(lh_session::fold::State::replay(&session.log).is_ok());
}

/// The log a fault left is one a fresh reader has nothing to add to: the turn
/// it ended is closed in the log and what waited is given back, so the next
/// owner of the session writes no second end.
#[test]
fn a_log_a_fault_left_recovers_to_nothing_more() {
    let mut session = Session::new(auto());

    session.prompt("run it");
    session.reply(calls(&[("c1", "echo one")]));
    session.prompt("after");

    let stray = Message::tool("c9".into(), ToolResult::new(Status::Exited), "ok".into());
    let effects = session.machine.handle(
        Input::Ran {
            call: "c1".into(),
            ran: Ok(Box::new(stray)),
        },
        session.now(),
    );
    assert!(session.ended(effects).is_some(), "the machine faulted");

    // Read again by whoever comes next: the turn's end and the withdrawal are
    // both in it, so `recover` has nothing of its own to say.
    let mut reader = Session::resumed(auto(), session.log.clone());
    let written = reader.log.len();
    let effects = reader.machine.recover(reader.now());
    assert_eq!(effects.len(), 0, "recover asked for nothing");
    assert_eq!(reader.log.len(), written, "recover wrote no record");

    let ends = |log: &[Record]| {
        log.iter()
            .filter(|record| matches!(record, Record::Done(_)))
            .count()
    };

    assert_eq!(ends(&reader.log), 1, "one end, and no second");
    assert!(reader.machine.state().queue().is_empty(), "and none waits");
}

#[test]
fn a_steered_turn_leaves_stopping_once_the_prompt_goes() {
    use lh_core::conversation::Status;
    use lh_core::status::Phase;

    // Steered while the request is out: the next request is not stopping.
    let mut session = Session::new(auto());
    session.prompt("first");
    let first = session.request();
    session.prompt("override now");
    session.feed(Input::Steer);
    assert_eq!(session.phase(), Some(Phase::Stopping));
    session.feed(Input::Replied {
        request: first,
        exchange: Box::new(cancelled("")),
    });
    let second = session.request();
    assert_eq!(session.phase(), Some(Phase::Requested));

    // Steered while a call runs: the same, once the call is killed.
    session.feed(Input::Replied {
        request: second,
        exchange: Box::new(calls(&[("c1", "sleep 99")])),
    });
    session.prompt("skip tools");
    session.feed(Input::Steer);
    assert_eq!(session.phase(), Some(Phase::Stopping));
    session.ran("c1", Status::Cancelled);
    let _ = session.request();
    assert_eq!(session.phase(), Some(Phase::Requested));
}
