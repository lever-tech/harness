use lh_client::record::{Completion, Outcome, PREVIEW_LIMIT, Record, VERSION};
use lh_core::{
    conversation::{Assistant, Call, End, Message, ToolMessage, ToolResult},
    error::{Error, Fact},
    grant::{Grant, Layer, Tree},
    model::ModelResult,
    record::InputOrigin,
    status::Phase,
    text,
    time::{Moment, Wall},
    usage::Speed,
    value::{Id, Kind, Ref},
};
use lh_session::{
    fold::State,
    machine::{Config, Effect, Exchange, Input, Machine, Now, Sent, ShellLimits},
    retry::Budget,
};
use serde_json::{Value, json};

pub const CLIENT: &str = "00000000000000aa";

/// The records a new session has before anything happens: the session, its
/// frame, which offers every tool, and the grant its machine writes first.
pub const OPENING: usize = 3;

pub fn opening() -> Vec<Record> {
    let records = json!([
        {"type": "session", "version": VERSION, "shells": [{"name": "shell", "launcher": ["sh", "-c"]}],
         "directory": "/", "created_ms": 1},
        {"type": "frame", "endpoint": "https://example.test/v1", "wire": "chat_completions",
         "model": "m", "max_tokens": null, "instructions": "be brief",
         "tools": [{"name": "shell", "parameters": {"properties": {}}},
                   {"name": "mcp"}, {"name": "agent"}],
         "extra_body": null, "cache_ttl": null},
    ]);

    serde_json::from_value(records).unwrap()
}

/// One layer, of the profile `default`, with these rules and the mount
/// `ROOT`.
pub fn grant(policy: Value, auto: bool) -> Grant {
    let own = Layer {
        profile: "default".into(),
        policy: serde_json::from_value(policy).unwrap(),
        mounts: ["ROOT".to_owned()].into(),
        ..Layer::default()
    };
    let tree = Tree {
        auto,
        running: 4,
        attended: true,
    };

    Grant::root(tree, own)
}

/// A child completion record with its answer stored under `load`, for the
/// machine tests that do not run a real daemon object store.
pub fn completion(child: &str, load: &str, answer: &str) -> Completion {
    let bytes = answer.len() as u64;
    let seed = answer.bytes().fold(1u64, |sum, byte| {
        sum.wrapping_mul(131).wrapping_add(byte as u64)
    });
    let id = Id::try_from(format!("{seed:064x}")).unwrap();

    Completion {
        child: child.into(),
        header: format!("{child} finished"),
        load: load.into(),
        bytes,
        preview: text::prefix(answer, PREVIEW_LIMIT).to_owned(),
        value: Some(Ref {
            id,
            kind: Kind::Bytes,
            bytes,
            media: None,
            partial: false,
            lines: None,
        }),
        problem: None,
    }
}

/// What the profile says of the shell `name`: how long its commands may
/// take, and how much of their output the model reads.
pub fn limits(name: &str, timeout_s: u32, output_bytes: usize) -> ShellLimits {
    ShellLimits {
        name: name.into(),
        timeout: timeout_s.into(),
        max_timeout: lh_core::conversation::TIMEOUT_LIMIT.into(),
        output_bytes,
        moves: false,
    }
}

pub fn config(policy: Value) -> Config {
    Config {
        grant: grant(policy, false),
        shells: vec![limits("shell", 60, 32768)],
        retry: Budget::default(),
        ..Config::default()
    }
}

pub fn auto() -> Config {
    Config {
        grant: grant(json!({}), true),
        ..config(json!({}))
    }
}

/// A session and its owner: the log it wrote, the effects not yet looked at.
pub struct Session {
    pub machine: Machine,
    pub log: Vec<Record>,
    pub effects: Vec<Effect>,
    pub ms: u64,
    pub keys: u64,
}

impl Session {
    pub fn new(config: Config) -> Self {
        Self {
            keys: 0,
            ..Self::resumed(config, opening())
        }
    }

    pub fn resumed(config: Config, log: Vec<Record>) -> Self {
        let state = State::replay(&log).unwrap();
        let (machine, first) = Machine::new(config, state).unwrap();

        let mut session = Self {
            machine,
            log,
            effects: Vec::new(),
            ms: 1_000,
            // Past every key a resumed log may hold.
            keys: 100,
        };

        // The grant, unless the log's last is the same: part of the opening.
        session.take(first);
        session.effects.clear();
        session
    }

    pub fn now(&self) -> Now {
        Now {
            at: Moment::from_millis(self.ms),
            wall: Wall::from_millis(1_700_000_000_000 + self.ms),
        }
    }

    pub fn pass(&mut self, ms: u64) {
        self.ms += ms;
    }

    pub fn take(&mut self, effects: Vec<Effect>) {
        if let Some(error) = self.ended(effects) {
            panic!("the machine faulted: {error:?}");
        }
    }

    /// Takes what the machine asks of a session that cannot go on: the
    /// records are the log's as ever, and what it faulted with is given back
    /// for the test to read instead of ending it.
    pub fn ended(&mut self, effects: Vec<Effect>) -> Option<Error> {
        let mut fault = None;

        for effect in effects {
            if let Effect::Append(record) = &effect {
                self.log.push((**record).clone());
            }
            if let Effect::Fault(error) = &effect {
                fault = Some(error.clone());
            }
            self.effects.push(effect);
        }

        fault
    }

    pub fn feed(&mut self, input: Input) {
        let effects = self.machine.handle(input, self.now());
        self.take(effects);
    }

    pub fn prompt(&mut self, text: &str) {
        self.keys += 1;
        self.feed(Input::Prompt {
            own: None,
            attended: false,
            client: CLIENT.into(),
            key: self.keys,
            text: text.into(),
            files: Vec::new(),
            origin: InputOrigin::View,
            grant: None,
        });
    }

    /// The request that is out, which must be the only one asked for since
    /// the last look.
    pub fn request(&mut self) -> u64 {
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

    pub fn request_body(&mut self) -> (u64, Box<lh_session::machine::Request>) {
        let index = self
            .effects
            .iter()
            .position(|effect| matches!(effect, Effect::Request { .. }))
            .expect("a request is out");
        let Effect::Request { id, request } = self.effects.remove(index) else {
            unreachable!()
        };
        assert!(!self.has(|effect| matches!(effect, Effect::Request { .. })));
        (id, request)
    }

    pub fn reply(&mut self, exchange: Exchange) {
        let request = self.request();
        self.feed(Input::Replied {
            request,
            exchange: Box::new(exchange),
        });
    }

    pub fn ran(&mut self, call: &str, end: End) {
        let result = ToolResult::new(end);
        let text = result.headline();
        let message = ToolMessage::new(call.into(), result, text);

        self.feed(Input::Ran {
            call: call.into(),
            ran: Ok(Box::new(message)),
        });
    }

    pub fn phase(&self) -> Option<Phase> {
        let status = self.machine.status(self.now().at);
        status.map(|status| status.phase)
    }

    pub fn has(&self, wanted: impl Fn(&Effect) -> bool) -> bool {
        self.effects.iter().any(wanted)
    }

    pub fn runs(&self, call: &str) -> bool {
        self.has(|effect| matches!(effect, Effect::Run(request) if request.request.call() == call))
    }

    /// The log after its opening, one word per record. The notes are left
    /// out: a first turn begins with one, which says what the session
    /// works with, and `settings` checks what they say and when.
    pub fn kinds(&self) -> Vec<String> {
        let kinds = self.log[OPENING..].iter().map(kind);

        kinds.filter(|kind| kind != "note").collect()
    }
}

/// What `messages` say, a text each. The notes are left out: see `kinds`.
/// Why a call did not run, as its result says.
pub fn why(result: &ToolResult) -> Option<&str> {
    match &result.end {
        End::Skipped { why, .. } => why.as_deref(),
        _ => None,
    }
}

pub fn texts<'a>(messages: impl IntoIterator<Item = &'a Message>) -> Vec<String> {
    let said = messages.into_iter();
    let said = said.filter(|message| !matches!(message, Message::Note(_)));

    said.map(|message| message.content().unwrap_or_default().to_owned())
        .collect()
}

pub fn kind(record: &Record) -> String {
    let value = serde_json::to_value(record).unwrap();
    let name = value["type"].as_str().unwrap();

    let detail = match record {
        // What the conversation works with, said by nobody.
        Record::Message { message, .. } if matches!(**message, Message::Note(_)) => {
            return "note".to_owned();
        }
        Record::Message { message, .. } => {
            let role = value["message"]["role"].as_str().unwrap().to_owned();
            match &message.result() {
                Some(result) => {
                    let status = serde_json::to_value(result.end.status()).unwrap();
                    let reason = serde_json::to_value(result.end.skip()).unwrap();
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

pub fn exchange(result: Result<ModelResult, Error>, status: u16) -> Exchange {
    Exchange {
        result,
        usage: None,
        content: String::new(),
        reasoning: String::new(),
        reasoning_field: None,
        status,
        retry_after_ms: None,
        resets_ms: None,
        bytes: 0,
        output_ms: None,
        answer_ms: None,
        request_id: None,
        cost_usd_estimate: None,
        cold_usd_estimate: None,
        sent: Sent {
            body_sha256: "0123456789abcdef".into(),
            prefix: None,
            unsent_thinking: 0,
        },
    }
}

pub fn answer(text: &str) -> Exchange {
    said(Assistant::text(text.into()))
}

pub fn calls(commands: &[(&str, &str)]) -> Exchange {
    let tool_calls = (commands.iter())
        .map(|(id, command)| {
            let arguments = json!({ "command": command }).to_string();
            Call::shell((*id).into(), arguments)
        })
        .collect();

    said(Assistant {
        tool_calls,
        ..Assistant::default()
    })
}

pub fn said(message: Assistant) -> Exchange {
    let reply = ModelResult {
        message,
        usage: None,
        speed: Speed::default(),
        replaced: Vec::new(),
    };

    exchange(Ok(reply), 200)
}

pub fn failed(name: &'static str, status: u16) -> Exchange {
    let error = Error::new(name).with(Fact::Status(status));
    exchange(Err(error), status)
}

pub fn cancelled(shown: &str) -> Exchange {
    Exchange {
        content: shown.into(),
        ..exchange(Err(Error::new(Error::CANCELLED)), 200)
    }
}

pub fn outcome(session: &Session) -> Outcome {
    let done = session.log.iter().rev().find_map(|record| match record {
        Record::Done(done) => Some(done),
        _ => None,
    });

    done.expect("a turn ended").outcome
}
