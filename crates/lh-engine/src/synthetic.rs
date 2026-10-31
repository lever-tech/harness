//! `SyntheticHost`: a host with no effects, whose provider plays scripted
//! replies on a clock that moves only when the engine waits, and the
//! in-process scenario runner over `tests/scenarios/*.json` (CR02). The
//! binary runner plays the same tables through the native host; both must
//! give the records each table names.
use crate::{
    Engine, Run,
    host::{Boundary, Host, Renewal},
    model::{Exchange, ModelRequest, log},
    settings::EngineSettings,
};
use lh_core::{
    conversation::{Message, Role},
    digest::Digest,
    error::{Error, Fact, Result},
    event::Event,
    history::History,
    media::{Kind, Urls},
    record::{Frame, Header, Record},
    time::Moment,
    usage::{Speed, Usage},
    wire::{ModelResult, Wire},
};
use serde_json::Value;
use std::{collections::VecDeque, time::Duration};

/// One scripted reply.
#[derive(Clone, Debug, Default)]
pub struct Reply {
    /// The HTTP status; anything but 200 fails `HttpStatus`.
    pub status: u16,
    pub text: String,
    pub usage: Option<Usage>,
    /// The wait a 429 or 5xx asks for, in seconds.
    pub retry_after: Option<u64>,
    /// The routing token its head carries.
    pub affinity: Option<String>,
    /// The run is stopped while this reply streams: it never completes.
    pub hold: bool,
    /// The run is stopped just as this reply completes.
    pub stop: bool,
}
impl Reply {
    pub fn text(text: &str) -> Self {
        Self {
            status: 200,
            text: text.into(),
            ..Self::default()
        }
    }
    pub fn status(status: u16) -> Self {
        Self {
            status,
            ..Self::default()
        }
    }
}

/// What one attempt sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    /// Which credential: 0 for the first, one more for each renewal.
    pub key: usize,
    pub affinity: Option<String>,
    pub body: Vec<u8>,
}

pub struct SyntheticHost {
    history: History,
    /// Every record appended, in order.
    pub records: Vec<Record>,
    /// Every event reported, records included, in order.
    pub events: Vec<Event>,
    /// What each attempt sent.
    pub sent: Vec<Sent>,
    replies: VecDeque<Reply>,
    /// What each renewal gives, in order; `Renewed` once these run out.
    pub renewals: VecDeque<Renewal>,
    now: Moment,
    key: usize,
    stopped: bool,
}
impl SyntheticHost {
    /// A session whose newest frame is `frame`, with `replies` to play.
    pub fn new(frame: Frame, replies: Vec<Reply>) -> Self {
        let header = Header {
            environment: vec!["/bin/sh".into(), "-c".into()]
                .try_into()
                .expect("a plain launcher"),
            created_ms: 0,
        };
        let mut history = History::new(header);
        (history.apply(Record::Frame(frame))).expect("a valid frame");
        Self {
            history,
            records: Vec::new(),
            events: Vec::new(),
            sent: Vec::new(),
            replies: replies.into(),
            renewals: VecDeque::new(),
            now: Moment::default(),
            key: 0,
            stopped: false,
        }
    }
    /// Stops the run, as a user's interrupt does.
    pub fn stop(&mut self) {
        self.stopped = true;
    }
    /// A new run on the same session: the stop is the last run's.
    pub fn resume(&mut self) {
        self.stopped = false;
    }
    fn cancelled(&self) -> Result<()> {
        match self.stopped {
            true => Err(Error::new(Error::CANCELLED)),
            false => Ok(()),
        }
    }
}
impl Host for SyntheticHost {
    fn history(&self) -> &History {
        &self.history
    }
    fn append(&mut self, record: Record) -> Result<()> {
        self.history.apply(record.clone())?;
        self.records.push(record);
        Ok(())
    }
    fn failed(&self) -> bool {
        false
    }
    fn observe(&mut self, event: Event) -> Result<()> {
        self.events.push(event);
        Ok(())
    }
    fn now(&self) -> Moment {
        self.now
    }
    fn pause(&mut self, at: Boundary) -> Result<()> {
        self.cancelled()?;
        if let Boundary::Until(until) = at {
            self.now = self.now.max(until);
        }
        Ok(())
    }
    fn media(&mut self, _taken: &[Kind]) -> Result<Urls> {
        match (self.history.messages.iter()).any(|m| !m.files.is_empty()) {
            true => Err(Error::new("MissingMedia")),
            false => Ok(Urls::default()),
        }
    }
    fn post(&mut self, request: ModelRequest<'_>) -> Exchange {
        self.sent.push(Sent {
            key: self.key,
            affinity: request.affinity.map(str::to_owned),
            body: request.body.bytes.clone(),
        });
        let reply = self.replies.pop_front().unwrap_or_default();
        self.now = self.now.after(1);
        self.stopped |= reply.hold || reply.stop;
        let retry_after = (reply.retry_after)
            .filter(|_| matches!(reply.status, 429 | 500..=599))
            .map(Duration::from_secs);
        let result = match reply.status {
            _ if reply.hold => Err(Error::new(Error::CANCELLED)),
            200 => Ok(ModelResult {
                message: Message::text(Role::Assistant, reply.text.clone()),
                usage: reply.usage,
                speed: Speed::default(),
                replaced: Vec::new(),
            }),
            0 => Err(Error::new("NoReply")),
            status => Err(Error::new("HttpStatus").with(Fact::Status(status))),
        };
        Exchange {
            result,
            content: String::new(),
            reasoning: String::new(),
            status: reply.status,
            retry_after,
            bytes: 0,
            output_ms: None,
            answer_ms: None,
            request_id: None,
            affinity: reply.affinity,
        }
    }
    fn renew_credential(&mut self) -> Result<Renewal> {
        let renewal = self.renewals.pop_front().unwrap_or(Renewal::Renewed);
        if renewal == Renewal::Renewed {
            self.key += 1;
        }
        Ok(renewal)
    }
    fn credential_failure(&self, error: Error) -> Error {
        error
    }
}

/// What a table's run left: the records from the user's message through
/// `done`, each as the tables name it, and the credential of each request.
#[derive(Debug, PartialEq, Eq)]
pub struct Played {
    pub records: Vec<String>,
    pub keys: Vec<usize>,
}

/// Plays a table's one run through the engine and `SyntheticHost`, or
/// `None` for a table that needs what the engine does not run yet: tools,
/// children, queued input, or reply bytes only a decoder reads.
pub fn play(table: &Value, settings: EngineSettings, digest: Digest) -> Option<Played> {
    let steps = table["steps"].as_array()?;
    let (first, rest) = steps.split_first()?;
    let prompt = first["run"].as_str().or(first["start"].as_str())?;
    let interrupt = |s: &Value| s["interrupt"] == true;
    let only = |s: &Value| interrupt(s) || s.get("arrived").is_some() || s.get("exit").is_some();
    if table.get("config").is_some() || !rest.iter().all(only) {
        return None;
    }
    let interrupted = rest.iter().any(interrupt);
    let mut replies = Vec::new();
    for spec in table["replies"].as_array()? {
        let known = ["status", "retry_after", "hold", "times"];
        if spec
            .as_object()?
            .keys()
            .any(|k| !known.contains(&k.as_str()))
        {
            return None;
        }
        let reply = match spec["status"].as_u64() {
            Some(status) => Reply {
                retry_after: spec["retry_after"].as_u64(),
                ..Reply::status(status as u16)
            },
            None => Reply {
                hold: spec["hold"] == true && interrupted,
                ..Reply::text("synthetic reply")
            },
        };
        let times = spec["times"].as_u64().unwrap_or(1) as usize;
        replies.extend(std::iter::repeat_n(reply, times));
    }
    let wire = table["wire"].as_str().unwrap_or("chat_completions");
    let frame = Frame {
        endpoint: settings.profile.endpoint.clone(),
        wire: serde_json::from_value::<Wire>(wire.into()).ok()?,
        model: settings.profile.model.clone(),
        effort: None,
        max_tokens: settings.profile.max_tokens.map(|n| n.0),
        instructions: settings.prompts.instructions.clone(),
        tools: Vec::new(),
        extra_body: None,
        cache_ttl: None,
    };
    let engine = Engine::open(settings, digest, b"synthetic-session");
    let mut host = SyntheticHost::new(frame, replies);
    let mut run = Run::default();
    let message = Message::text(Role::User, prompt.into());
    let result = log(&mut host, Record::Started { at_ms: 0 })
        .and_then(|()| log(&mut host, Record::Message { message }))
        .and_then(|()| engine.call(&mut host, &mut run))
        .and_then(|reply| {
            log(
                &mut host,
                Record::Message {
                    message: reply.message,
                },
            )
        });
    let mut records: Vec<String> = host.records[1..].iter().map(describe).collect();
    records.push(match &result {
        Ok(()) => "done:completed".into(),
        Err(error) => format!("done:{}", error.name()),
    });
    let keys = host.sent.iter().map(|s| s.key).collect();
    Some(Played { records, keys })
}

/// One record as the tables name it: its type, and what it says.
fn describe(record: &Record) -> String {
    match record {
        Record::Message { message } => {
            let role = serde_json::to_value(message.role).unwrap_or_default();
            format!("message:{}", role.as_str().unwrap_or("?"))
        }
        Record::Attempt(attempt) => match &attempt.error {
            Some(error) => format!("attempt:{error}"),
            None => format!("attempt:{}", attempt.http_status),
        },
        other => {
            let value = serde_json::to_value(other).unwrap_or_default();
            value["type"].as_str().unwrap_or("?").to_owned()
        }
    }
}
