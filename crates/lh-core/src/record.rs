//! The records a session log holds: what a turn, an attempt, a policy
//! decision, a frame, and their outcome say, and whether each may be written.
//! Reading and writing the log itself is the host's, and so is the provider
//! state each reply is checked against.
use crate::{
    argv::{Argv, LAUNCHER_LIMIT},
    conversation::{Message, PROMPT_LIMIT, Role},
    error::{Error, Result},
    policy::{Action, Approval},
    text,
    trace::Trace,
    url::Url,
    usage::{Rate, Speed, Usage, UsageTotal},
    warming::Phase,
    wire::{CacheTtl, Effort, Wire},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Messages a web replay keeps in a session's tail. The terminal UI's
/// `follow_all` keeps every message. Both retain at most this many warm
/// exchanges; their lifetime billing is folded independently of the tail.
pub const REPLAY_LIMIT: usize = 64;
/// A failure's facts in one line, cut to this many bytes.
const DETAIL_LIMIT: usize = 4096;
/// The most bytes of a policy record's `why`.
pub const WHY_LIMIT: usize = 8192;

/// The command launcher the session began with, fixed for a loaded turn.
/// `/environment` records a later one as a settings record; lh edits neither.
/// Target context belongs to the launcher, whatever it is: a directory, a
/// host, a database. Where requests go and what the model sees are frames.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub environment: Argv,
    /// When the session began, unix milliseconds.
    pub created_ms: u64,
}
impl Header {
    /// A launcher whose program names a path names it absolute and plain:
    /// no `.` or `..` part, no doubled or trailing `/`.
    pub fn validate(&self) -> Result<()> {
        use std::path::{Component, PathBuf};
        self.environment
            .validate()
            .map_err(|e| e.field("environment"))?;
        let program = &self.environment.program;
        let plain = || {
            program.is_absolute()
                && (program.components())
                    .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
                && program.components().collect::<PathBuf>().as_os_str() == program.as_os_str()
        };
        if program.to_str().unwrap().contains('/') && !plain() {
            return Err(Error::new("InvalidArgv").field("environment"));
        }
        Ok(())
    }
}

/// How a completed invocation ended, as recorded in the session log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    ApprovalRequired,
}

/// One log line after the session record. `--json` prints each one as it is
/// written.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Record {
    Message {
        message: Message,
    },
    Policy(PolicyRecord),
    /// The conversation as the user rewrote it.
    Edit {
        messages: Vec<Entry>,
    },
    /// What the model sees from here on besides the messages.
    Frame(Frame),
    /// What `/name`, `/profile`, or `/effort` changed.
    Settings(Settings),
    /// A turn begins, at a wall-clock time.
    Started {
        at_ms: u64,
    },
    Attempt(Attempt),
    /// A billed cache refresh, never part of the conversation or a turn boundary.
    Warm(Warm),
    /// Opt-in local metadata; never part of the model-visible conversation.
    Trace(Trace),
    /// An `agent` call sends the child `name`, in `agents/NAME`, a message:
    /// the first starts it with `profile`, which it keeps.
    Child {
        name: String,
        profile: String,
    },
    /// The end of a turn.
    Done {
        outcome: Option<Outcome>,
        error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        at: Option<String>,
        /// Total invocation duration, including preflight, in milliseconds.
        ms: u64,
        /// Actual wall-clock completion time in Unix milliseconds; tracing only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_ms: Option<u64>,
    },
}
impl Record {
    /// The `done` record of a turn that ended with `result` after `ms`.
    pub fn done(result: &Result<Outcome>, ms: u64) -> Self {
        let Failure { error, detail, at } = Failure::of(result);
        let outcome = result.as_ref().ok().copied();
        Self::Done {
            outcome,
            error,
            detail,
            at,
            ms,
            at_ms: None,
        }
    }
}
/// One message of an edited conversation: the number of a message kept as it
/// was, or a new one.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum Entry {
    Keep(usize),
    New(Box<Message>),
}
/// The policy decision for one call, written before its result.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRecord {
    pub tool_call_id: String,
    /// A shell call's command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// An `mcp` call's server, tool, and arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpRecord>,
    /// The profile of the child an `agent` call sends a message to: the
    /// text its rules match. Waiting and stopping have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub decision: Option<Action>,
    /// The number from 1 of the policy rule that decided, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<u32>,
    /// Which rule decided and how, as `policy::describe` says it, with a
    /// program's reason for an ask; none when no rule was consulted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub approval: Option<Approval>,
}
/// What an `mcp` call asks of which server: a list without a tool, a
/// description without arguments, else a call.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct McpRecord {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Value>>,
}
/// What a turn runs with and the request never carries: the session's name,
/// the profile and explicit effort that answer, and the launcher its
/// commands run through once `/environment` changed it from the header's.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub name: Option<String>,
    pub profile: String,
    pub effort: Option<Effort>,
    pub environment: Option<Argv>,
}
impl Settings {
    /// Whether this is news against what a host last read or wrote. One
    /// predicate serves the terminal and the HTTP adapter, so neither can
    /// adopt a setting the other would call settled.
    pub fn differs(&self, settled: Option<&Settings>) -> bool {
        settled != Some(self)
    }
    pub fn valid(&self) -> bool {
        let applies = self
            .environment
            .as_ref()
            .is_none_or(|argv| argv.validate().is_ok() && argv.bytes() <= LAUNCHER_LIMIT);
        applies
            && self.name.as_deref().is_none_or(text::valid_label)
            && text::valid_label(&self.profile)
    }
}
/// Where requests go, how, and everything they carry besides the messages,
/// as the profile gave it when the frame was written: requests use the
/// newest frame, never the configuration as it is now, so an edit to the
/// file cannot break the cached prefix. Tools are as lh builds them, before
/// any wire's form.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub endpoint: String,
    pub wire: Wire,
    pub model: String,
    pub effort: Option<Effort>,
    pub max_tokens: Option<u32>,
    /// The system message.
    pub instructions: String,
    pub tools: Vec<Value>,
    pub extra_body: Option<Map<String, Value>>,
    pub cache_ttl: Option<CacheTtl>,
}
impl Frame {
    pub fn valid(&self) -> bool {
        let named = |tool: &Value| tool.get("name").is_some_and(Value::is_string);
        Url::endpoint(&self.endpoint).is_ok()
            && text::valid(&self.model, 256)
            && self.instructions.len() <= PROMPT_LIMIT
            && self.max_tokens != Some(0)
            && self.tools.iter().all(named)
    }
    /// The system message it makes.
    pub fn system(&self) -> Message {
        Message::text(Role::System, self.instructions.trim_end().to_owned())
    }
    /// The tool named `name`, if it offers one.
    pub fn tool(&self, name: &str) -> Option<&Value> {
        (self.tools.iter()).find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
    }
}
/// One HTTP exchange with the model, as raw facts: never content, a key, or
/// a header. `retry_ms` is set when another attempt follows. `output_ms` is
/// when the stream's output first and last grew, since the attempt began, and
/// `answer_ms` the same for the answer alone. `body_sha256` is a short hash
/// of the request body: two requests that share a prefix share it, so a
/// cache hit or a prefix break is auditable.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    pub attempt: u32,
    pub http_status: u16,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    pub bytes: usize,
    pub ms: u64,
    pub retry_ms: Option<u64>,
    pub output_ms: Option<[u64; 2]>,
    pub answer_ms: Option<[u64; 2]>,
    pub usage: Option<Usage>,
    /// The server's own timing, from llama.cpp.
    pub timings: Option<Speed>,
    /// Absent only in the redacted wire form; canonical metadata requires it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body_sha256: String,
    /// Replies whose thinking the body left out: their provider state did
    /// not go, or history before them changed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unsent_thinking: usize,
    /// The cost at the rates of the profile in use, when the provider
    /// reported none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd_estimate: Option<f64>,
}
fn is_zero(count: &usize) -> bool {
    *count == 0
}
impl Attempt {
    /// Validate canonical attempt metadata, as session readers and writers
    /// do. A failed attempt may carry usage: a reply decoded whole and then
    /// refused, or cancelled late, was still billed.
    pub fn valid(&self) -> bool {
        let span = |span: Option<[u64; 2]>| span.is_none_or(|[first, last]| first <= last);
        let server = |rate: Option<Rate>| rate.is_none_or(|rate| !rate.measured);
        let timings = self
            .timings
            .is_none_or(|t| server(t.encode) && server(t.decode));
        valid_failure(&self.error, &self.detail, &self.at)
            && self.attempt > 0
            && span(self.output_ms)
            && span(self.answer_ms)
            && timings
            && (self.cost_usd_estimate).is_none_or(|cost| cost.is_finite() && cost >= 0.0)
            && self.body_sha256.len() == 16
            && self.body_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    }
    /// The server's timing, else decode measured from the stream. Reasoning
    /// counted apart may be hidden, generated before the answer streams, so
    /// then only the answer and its tokens are timed. A span under a second is
    /// a burst, not a measurement, and yields no rate.
    pub fn speed(&self) -> Speed {
        let server = self.timings.unwrap_or_default();
        let measured = self.usage.and_then(|usage| {
            let (tokens, [first, last]) = match usage.reasoning_tokens {
                Some(reasoning) => (
                    usage.completion_tokens.saturating_sub(reasoning),
                    self.answer_ms?,
                ),
                None => (usage.completion_tokens, self.output_ms?),
            };
            // The first token arrives as the timing starts.
            Rate::measured(tokens.saturating_sub(1), last - first)
        });
        Speed {
            decode: server.decode.or(measured),
            ..server
        }
    }
    /// How long the attempt reasoned before its answer began, when the
    /// provider counted reasoning and timed both spans. Thinking that took
    /// under a second is a burst, not a section of a turn, and yields none.
    pub fn thinking(&self) -> Option<u64> {
        self.usage?.reasoning_tokens.filter(|count| *count > 0)?;
        let [output, _] = self.output_ms?;
        let [answer, _] = self.answer_ms?;
        answer.checked_sub(output).filter(|ms| *ms >= 1_000)
    }
    /// What it adds to `total`: the tokens and speed of a reply, or of one
    /// that failed after its usage arrived; or, for one that failed after
    /// output began without it, tokens spent but never counted.
    pub fn count(&self, total: &mut UsageTotal) {
        if self.error.is_none() || self.usage.is_some() {
            total.add(self.usage, self.cost_usd_estimate);
            total.timed(self.speed());
        } else if self.output_ms.is_some() {
            total.add(None, None);
        }
    }
}
/// One cache refresh against the request snapshot at the log boundary
/// `source`. Only exchange metadata is kept: no generated message or provider
/// state may enter the conversation. `at_ms` is the request's wall-clock time.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Warm {
    pub at_ms: u64,
    pub phase: Phase,
    pub source: u64,
    pub exchange: Attempt,
}
impl Warm {
    /// An unusable answer can still have trustworthy provider metering.
    pub fn valid(&self) -> bool {
        self.exchange.valid()
    }
    /// Count the exchange even when its discarded answer was empty, capped,
    /// or failed. Missing metering remains unknown, never a free refresh.
    pub fn count(&self, total: &mut UsageTotal) {
        total.add(self.exchange.usage, self.exchange.cost_usd_estimate);
        total.timed(self.exchange.speed());
        // Input accounting can precede unknown generated output on a broken
        // stream. Keep that observed spend, but never call the bill complete.
        if self.exchange.error.is_some() {
            total.complete = false;
            total.unpriced = true;
        }
    }
}
/// How a record or event names a failure: `error`, the name scripts match;
/// then `detail`, its facts in one line, when it has any, and `at`, where in
/// lh it was made.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Failure {
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}
impl Failure {
    pub fn of<T>(result: &Result<T>) -> Self {
        let Err(error) = result else {
            return Self::default();
        };
        let detail = error.to_string();
        Self {
            error: Some(error.name().into()),
            detail: (!error.facts().is_empty()).then(|| text::prefix(&detail, DETAIL_LIMIT).into()),
            at: Some(error.location().to_string()),
        }
    }
}
/// A record's `error`, `detail`, and `at`, as a failure names them.
pub fn valid_failure(error: &Option<String>, detail: &Option<String>, at: &Option<String>) -> bool {
    match error {
        None => detail.is_none() && at.is_none(),
        Some(error) => {
            text::valid(error, 64)
                && error.bytes().all(|b| b.is_ascii_alphanumeric())
                && detail
                    .as_deref()
                    .is_none_or(|d| text::valid(d, DETAIL_LIMIT))
                && at.as_deref().is_none_or(|at| text::valid(at, 256))
        }
    }
}

/// A child of the session: its profile, and how many messages its parent
/// sent it; the user may have sent it others.
#[derive(Clone, Debug, PartialEq)]
pub struct Child {
    pub profile: String,
    pub sent: u64,
}

#[cfg(test)]
mod warming_tests {
    use super::*;
    use serde_json::json;

    fn warm() -> Warm {
        Warm {
            at_ms: 12,
            phase: Phase::Idle,
            source: 10,
            exchange: Attempt {
                attempt: 1,
                http_status: 200,
                error: Some("IncompleteResponse".into()),
                usage: Some(
                    Usage::parse(&json!({
                        "prompt_tokens": 100, "completion_tokens": 1, "cost": 0.25
                    }))
                    .unwrap(),
                ),
                cost_usd_estimate: Some(0.5),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            },
        }
    }

    #[test]
    fn failed_exchanges_keep_their_metering() {
        let mut warm = warm();
        assert!(warm.valid());
        // A model attempt that failed after its usage arrived keeps it too.
        assert!(warm.exchange.valid());
        let mut attempt = UsageTotal::default();
        warm.exchange.count(&mut attempt);
        assert_eq!((attempt.prompt, attempt.completion), (100, 1));
        assert_eq!(attempt.cost_usd, 0.25);
        let mut total = UsageTotal::default();
        warm.count(&mut total);
        assert_eq!((total.prompt, total.completion), (100, 1));
        assert_eq!(total.cost_usd, 0.25);
        assert!(!total.complete && total.priced && total.unpriced && !total.estimated);
        warm.exchange.usage.as_mut().unwrap().cost_usd = None;
        let mut estimated = UsageTotal::default();
        warm.count(&mut estimated);
        assert_eq!(estimated.cost_usd, 0.5);
        assert!(estimated.estimated);
        warm.exchange.usage = None;
        let mut unknown = UsageTotal::default();
        warm.count(&mut unknown);
        assert!(!unknown.complete && unknown.unpriced);
    }

    #[test]
    fn warming_shares_metadata_checks_and_has_a_strict_round_trip() {
        let warm = warm();
        let value = serde_json::to_value(Record::Warm(warm.clone())).unwrap();
        assert_eq!(value["type"], "warm");
        assert_eq!(value["phase"], "idle");
        let Record::Warm(decoded) = serde_json::from_value(value.clone()).unwrap() else {
            panic!("expected warm record");
        };
        assert_eq!(decoded, warm);
        let mut invalid = value;
        invalid["extra"] = json!(true);
        assert!(serde_json::from_value::<Record>(invalid).is_err());
        for mutation in 0..5 {
            let mut invalid = warm.clone();
            match mutation {
                0 => invalid.exchange.attempt = 0,
                1 => invalid.exchange.body_sha256.clear(),
                2 => invalid.exchange.output_ms = Some([2, 1]),
                3 => invalid.exchange.cost_usd_estimate = Some(f64::NAN),
                4 => invalid.exchange.error = Some("not an error name".into()),
                _ => unreachable!(),
            }
            assert!(!invalid.valid());
        }
    }
}

#[cfg(test)]
mod warming_partial_tests {
    use super::*;
    #[test]
    fn partial_refresh_keeps_observed_billing_without_claiming_a_final_bill() {
        let warm = Warm {
            at_ms: 1,
            phase: Phase::Streaming,
            source: 128,
            exchange: Attempt {
                attempt: 1,
                http_status: 200,
                error: Some("IncompleteStream".into()),
                usage: Some(
                    Usage::parse(&serde_json::json!({
                        "prompt_tokens": 1000, "completion_tokens": 0
                    }))
                    .unwrap(),
                ),
                cost_usd_estimate: Some(0.01),
                body_sha256: "0123456789abcdef".into(),
                ..Attempt::default()
            },
        };
        assert!(warm.valid());
        let mut total = UsageTotal::default();
        warm.count(&mut total);
        assert_eq!(total.prompt, 1000);
        assert_eq!(total.cost_usd, 0.01);
        assert!(total.priced && total.estimated && total.unpriced);
        assert!(!total.complete);
    }
}
