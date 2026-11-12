//! Turns, driven by values: no thread, no sleep, no clock.
use lh_core::{
    conversation::{Call, Message, Role, Status, ToolResult},
    error::{Error, Fact},
    policy::{Action, Approval},
    record::InputOrigin,
    status::Phase,
    time::{Moment, Wall},
    usage::Speed,
    wire::ModelResult,
};
use lh_session::{
    fold::State,
    machine::{Config, Delta, Effect, Exchange, Input, Live, Machine, Now, Ruling, Sent},
    record::{Outcome, Record, VERSION},
    retry::Budget,
};
use serde_json::{Value, json};

const CLIENT: &str = "00000000000000aa";

fn opening() -> Vec<Record> {
    let records = json!([
        {"type": "session", "version": VERSION, "shell": ["sh", "-c"], "created_ms": 1},
        {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
         "model": "m", "effort": null, "max_tokens": null, "instructions": "be brief",
         "tools": [{"name": "shell", "parameters": {"properties": {}}}],
         "extra_body": null, "cache_ttl": null},
    ]);

    serde_json::from_value(records).unwrap()
}

fn config(policy: Value) -> Config {
    Config {
        profile: "default".into(),
        auto: false,
        approver: true,
        policy: serde_json::from_value(policy).unwrap(),
        command_timeout_s: 60,
        retry: Budget::default(),
    }
}

fn auto() -> Config {
    Config {
        auto: true,
        ..config(json!({}))
    }
}

/// A session and its owner: the log it wrote, the effects not yet looked at.
struct Session {
    machine: Machine,
    log: Vec<Record>,
    effects: Vec<Effect>,
    ms: u64,
    keys: u64,
}

impl Session {
    fn new(config: Config) -> Self {
        Self {
            keys: 0,
            ..Self::resumed(config, opening())
        }
    }

    fn resumed(config: Config, log: Vec<Record>) -> Self {
        let state = State::replay(&log).unwrap();

        Self {
            machine: Machine::new(config, state),
            log,
            effects: Vec::new(),
            ms: 1_000,
            // Past every key a resumed log may hold.
            keys: 100,
        }
    }

    fn now(&self) -> Now {
        Now {
            at: Moment::from_millis(self.ms),
            wall: Wall::from_millis(1_700_000_000_000 + self.ms),
        }
    }

    fn pass(&mut self, ms: u64) {
        self.ms += ms;
    }

    fn take(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            if let Effect::Append(record) = &effect {
                self.log.push((**record).clone());
            }
            if let Effect::Fault(error) = &effect {
                panic!("the machine faulted: {error:?}");
            }
            self.effects.push(effect);
        }
    }

    fn feed(&mut self, input: Input) {
        let effects = self.machine.handle(input, self.now());
        self.take(effects);
    }

    fn prompt(&mut self, text: &str) {
        self.keys += 1;
        self.feed(Input::Prompt {
            client: CLIENT.into(),
            key: self.keys,
            text: text.into(),
            origin: InputOrigin::View,
        });
    }

    /// The request that is out, which must be the only one asked for since
    /// the last look.
    fn request(&mut self) -> u64 {
        let mut ids = Vec::new();

        self.effects.retain(|effect| match effect {
            Effect::Request { id, .. } => {
                ids.push(*id);
                false
            }
            _ => true,
        });

        assert_eq!(ids.len(), 1, "one request is out");
        ids[0]
    }

    fn reply(&mut self, exchange: Exchange) {
        let request = self.request();
        self.feed(Input::Replied {
            request,
            exchange: Box::new(exchange),
        });
    }

    fn ran(&mut self, call: &str, status: Status) {
        let result = ToolResult::new(status);
        let text = result.headline();
        let message = Message::tool(call.into(), result, text);

        self.feed(Input::Ran {
            call: call.into(),
            ran: Ok(Box::new(message)),
        });
    }

    fn phase(&self) -> Option<Phase> {
        let status = self.machine.status(self.now().at);
        status.map(|status| status.phase)
    }

    fn has(&self, wanted: impl Fn(&Effect) -> bool) -> bool {
        self.effects.iter().any(wanted)
    }

    fn runs(&self, call: &str) -> bool {
        self.has(|effect| matches!(effect, Effect::Run(request) if request.call() == call))
    }

    /// The log after its opening, one word per record.
    fn kinds(&self) -> Vec<String> {
        self.log[2..].iter().map(kind).collect()
    }
}

fn kind(record: &Record) -> String {
    let value = serde_json::to_value(record).unwrap();
    let name = value["type"].as_str().unwrap();

    let detail = match record {
        Record::Message { message, .. } => {
            let role = value["message"]["role"].as_str().unwrap().to_owned();
            match &message.result {
                Some(result) => {
                    let status = serde_json::to_value(result.status).unwrap();
                    let reason = serde_json::to_value(result.reason).unwrap();
                    let word = reason.as_str().or(status.as_str()).unwrap();
                    format!("{role}:{word}")
                }
                None => role,
            }
        }
        Record::Attempt(attempt) => match &attempt.error {
            Some(error) => error.clone(),
            None => attempt.http_status.to_string(),
        },
        Record::Policy(policy) => {
            let decision = serde_json::to_value(policy.decision).unwrap();
            decision.as_str().unwrap_or("none").to_owned()
        }
        Record::Done(done) => {
            value["outcome"].as_str().unwrap_or_default().to_owned() + {
                assert!(done.timing.valid(), "the phases sum to the turn");
                ""
            }
        }
        _ => return name.to_owned(),
    };

    format!("{name}:{detail}")
}

fn exchange(result: Result<ModelResult, Error>, status: u16) -> Exchange {
    Exchange {
        result,
        usage: None,
        content: String::new(),
        reasoning: String::new(),
        status,
        retry_after_ms: None,
        bytes: 0,
        output_ms: None,
        answer_ms: None,
        request_id: None,
        cost_usd_estimate: None,
        sent: Sent {
            body_sha256: "0123456789abcdef".into(),
            prefix: None,
            unsent_thinking: 0,
        },
    }
}

fn answer(text: &str) -> Exchange {
    let message = Message::text(Role::Assistant, text.into());
    said(message)
}

fn calls(commands: &[(&str, &str)]) -> Exchange {
    let tool_calls = (commands.iter())
        .map(|(id, command)| {
            let arguments = json!({ "command": command }).to_string();
            Call::shell((*id).into(), arguments)
        })
        .collect();

    said(Message {
        content: None,
        tool_calls,
        ..Message::text(Role::Assistant, String::new())
    })
}

fn said(message: Message) -> Exchange {
    let reply = ModelResult {
        message,
        usage: None,
        speed: Speed::default(),
        replaced: Vec::new(),
    };

    exchange(Ok(reply), 200)
}

fn failed(name: &'static str, status: u16) -> Exchange {
    let error = Error::new(name).with(Fact::Status(status));
    exchange(Err(error), status)
}

fn cancelled(shown: &str) -> Exchange {
    Exchange {
        content: shown.into(),
        ..exchange(Err(Error::new(Error::CANCELLED)), 200)
    }
}

fn outcome(session: &Session) -> Outcome {
    let done = session.log.iter().rev().find_map(|record| match record {
        Record::Done(done) => Some(done),
        _ => None,
    });

    done.expect("a turn ended").outcome
}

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
    let (_, why) = session.machine.question().expect("a question is open");
    assert_eq!(why, "no shell rule matches: ask");

    session.feed(Input::Answer {
        call: "c1".into(),
        approval: Approval::Deny,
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
fn without_an_approver_the_turn_ends_and_nothing_of_the_batch_runs() {
    let rules = json!({"shell": {"ls": "allow"}});
    let unattended = Config {
        approver: false,
        ..config(rules)
    };
    let mut session = Session::new(unattended);

    session.prompt("go");
    session.reply(calls(&[("c1", "ls"), ("c2", "make install"), ("c3", "ls")]));

    assert!(
        !session.runs("c1"),
        "even the allowed call waits for the batch"
    );
    assert_eq!(
        session.kinds()[4..],
        [
            "message:assistant",
            "policy:allow",
            "policy:ask",
            "policy:none",
            "message:tool:not_run",
            "message:tool:approval_required",
            "message:tool:not_run",
            "done:approval_required"
        ]
    );
}

#[test]
fn a_policy_program_rules_before_anything_runs() {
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
    assert!(!session.runs("c1"), "the second call is not decided yet");

    session.feed(Input::Ruled {
        call: "c2".into(),
        ruling: Ok(Ruling {
            action: Action::Deny,
            why: Some("not here".into()),
        }),
    });
    assert!(session.runs("c1"));

    session.ran("c1", Status::Exited);
    assert_eq!(
        session.kinds()[5..],
        [
            "policy:allow",
            "policy:deny",
            "message:tool:exited",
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
        session.kinds()[7..],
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
        ["policy:allow", "message:tool:not_run", "done:cancelled"]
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
        client: CLIENT.into(),
        key: 2,
        text: "second".into(),
        origin: InputOrigin::View,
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
    let kinds = |cut: usize| {
        let mut session = Session::resumed(auto(), whole.log[..cut].to_vec());
        let effects = session.machine.recover(session.now());
        session.take(effects);

        session.kinds()[5..].to_vec()
    };

    assert_eq!(
        kinds(7),
        [
            "message:tool:not_run",
            "message:tool:not_run",
            "done:failed"
        ],
        "nothing was decided"
    );
    assert_eq!(
        kinds(9),
        [
            "policy:allow",
            "policy:allow",
            "message:tool:interrupted",
            "message:tool:not_run",
            "done:failed"
        ],
        "the first call was let through"
    );
    assert_eq!(
        kinds(10),
        [
            "policy:allow",
            "policy:allow",
            "message:tool:exited",
            "message:tool:interrupted",
            "done:failed"
        ],
        "the first call ended, the second was let through"
    );
}
