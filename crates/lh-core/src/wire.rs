//! The provider protocols. A profile speaks one wire: it turns the
//! conversation into a request body, and the reply stream back into a message.
//! Here are the wire values (which wire a profile speaks, the seal an edited
//! reply keeps, how a backend wants a reply's reasoning named back, how long
//! Claude keeps a cached prefix, the reasoning effort), the request bodies, the
//! stream decoding, and the prefix hash, with its digest from the host.
//!
//! It also holds what a record and a live line look like on the wire
//! (`Recorded`, `redact`): a table of what a view is told, not the log with
//! some fields hidden. What stays behind is the provider's seal, reasoning
//! text, the frame's instructions and tools, the trace, a failure's own
//! detail and place, and the rule number that decided a call.
pub mod anthropic;
pub mod chat;
pub mod responses;

use crate::{
    authority::Failure as AuthorityFailure,
    conversation::{Call, Message, Prompt, Replay, Role, ToolResult},
    digest::{Digest, hex},
    error::{Error, Result},
    live::Chunk,
    live::Kind as Live,
    media::{Media, Urls},
    policy::{Action, Approval},
    record::{Attempt, McpRecord, Outcome, PolicyRecord, Record, Settings, Warm},
    sse::{Event, Events},
    usage::{Speed, Usage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{borrow::Cow, io::BufRead};

/// Bytes one request body may take: a model request, or a refresh made
/// from one.
pub const BODY_LIMIT: usize = 512 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    #[default]
    ChatCompletions,
    OpenaiResponses,
    AnthropicMessages,
}
impl Wire {
    /// Every wire, in the order a picker offers them.
    pub const ALL: [Self; 3] = [
        Self::ChatCompletions,
        Self::OpenaiResponses,
        Self::AnthropicMessages,
    ];
    /// Efforts the wire takes: Claude has no `none` or `minimal`.
    pub fn efforts(self) -> &'static [Effort] {
        match self {
            Self::AnthropicMessages => &Effort::ANTHROPIC,
            _ => &Effort::ALL,
        }
    }
    /// The seal an edited reply keeps: its reasoning items, which go back
    /// while the reasoning still says what they do. Chat keeps none.
    pub fn edited(self, replay: &Replay) -> Option<Replay> {
        match self {
            Self::ChatCompletions => None,
            Self::OpenaiResponses => {
                let output = (replay.output.iter()).filter(|item| item["type"] == "reasoning");
                kept(replay, output.cloned().collect(), None)
            }
            Self::AnthropicMessages => {
                let output = (replay.output.iter()).take_while(|block| thinking(block));
                kept(replay, output.cloned().collect(), replay.prefix.clone())
            }
        }
    }
}
/// What an edited reply keeps of `replay`: `output`, its reasoning, after
/// `prefix`; none when that is empty.
fn kept(replay: &Replay, output: Vec<Value>, prefix: Option<String>) -> Option<Replay> {
    (!output.is_empty()).then(|| Replay {
        output,
        endpoint: replay.endpoint.clone(),
        wire: replay.wire,
        model: replay.model.clone(),
        prefix,
    })
}
/// A Claude content block that is thinking, whole or redacted.
pub fn thinking(block: &Value) -> bool {
    matches!(
        block["type"].as_str(),
        Some("thinking" | "redacted_thinking")
    )
}

/// The name a backend reads a replayed reply's reasoning under. On the chat
/// wire, most take `reasoning`; a gateway whose thinking mode checks every
/// assistant message takes `reasoning_content`, present even when the reply
/// had no reasoning text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reasoning {
    #[default]
    Text,
    Content,
}
impl Reasoning {
    /// The request field the reasoning goes in.
    pub fn field(self) -> &'static str {
        match self {
            Self::Text => "reasoning",
            Self::Content => "reasoning_content",
        }
    }
}

/// How long Claude keeps a cached prefix.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[default]
    #[serde(rename = "1h")]
    OneHour,
}

/// Reasoning effort sent to the provider. `Default` is explicit: the parameter
/// is omitted, which is also what an absent profile default means. `Disabled`
/// is the wire's explicit `none`; models with mandatory reasoning reject it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "none")]
    Disabled,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}
impl Effort {
    /// The OpenAI-compatible vocabulary, in picker order.
    pub const ALL: [Self; 8] = [
        Self::Default,
        Self::Disabled,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];
    /// Claude's vocabulary, in picker order.
    pub const ANTHROPIC: [Self; 6] = [
        Self::Default,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|effort| effort.label() == value)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Disabled => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
    pub fn wire(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            other => Some(other.label()),
        }
    }
}

/// One log record as the wire carries it: an explicit subset, never the log.
///
/// | record | what crosses |
/// |---|---|
/// | `Message` | role, content, calls, the call it answers, result, files |
/// | `Policy` | the call, its command or MCP request, decision, approval |
/// | `Edit` | the length it rewinds the history to |
/// | `Settings` | name, profile, effort |
/// | `Started` | when the turn began |
/// | `Attempt` | the counts, the speeds, the retry, the unsent replies |
/// | `Warm` | time, phase, source boundary, redacted exchange metadata |
/// | `Done` | outcome, error name, one-line detail, timings |
/// | `Child` | the child's name |
///
/// A `Frame` names the endpoint, the instructions, and the tools; a `Trace`
/// names the build, the host's limits, and where a child's prompt came from.
/// Both stay in the authority, and so do a message's `provider_state` and
/// reasoning text, an attempt's failure `detail` and `at`, a done record's
/// `at`, and the hash of the request body.
///
/// `Started` stands past the table on purpose: a turn in flight shows from the
/// `Started` it left, and the record holds one wall-clock number.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Recorded {
    Message {
        message: RecordedMessage,
    },
    Policy(RecordedPolicy),
    /// The history as the user rewrote it, as the length it rewinds to. The
    /// messages themselves never cross; a view that must show the rewritten
    /// tail resets and reads it again.
    Edit {
        rewound: usize,
    },
    Settings(RecordedSettings),
    /// A turn begins, at a wall-clock time.
    Started {
        at_ms: u64,
    },
    Attempt(RecordedAttempt),
    Warm(Warm),
    /// An `agent` call sends the child `name`, which is the child's identity.
    Child {
        name: String,
    },
    Done(Done),
}
impl Recorded {
    /// The wire form of `record`, or `None` when the record stays in the
    /// authority: a `Frame` and a `Trace` carry what no view may see.
    pub fn from_record(record: &Record) -> Option<Self> {
        Some(match record {
            Record::Message { message } => Self::Message {
                message: message.into(),
            },
            Record::Policy(policy) => Self::Policy(policy.into()),
            Record::Edit { messages } => Self::Edit {
                rewound: messages.len(),
            },
            Record::Settings(settings) => Self::Settings(settings.into()),
            Record::Started { at_ms } => Self::Started { at_ms: *at_ms },
            Record::Attempt(attempt) => Self::Attempt(attempt.into()),
            Record::Warm(warm) => {
                let mut warm = warm.clone();
                warm.exchange.detail = None;
                warm.exchange.at = None;
                warm.exchange.body_sha256.clear();
                Self::Warm(warm)
            }
            // The profile a child keeps is in the child's own log.
            Record::Child { name, .. } => Self::Child { name: name.clone() },
            // The record above is a `Done`, which `Done::of_record` takes.
            Record::Done { .. } => Self::Done(Done::of_record(record)?),
            Record::Frame(_) | Record::Trace(_) => return None,
        })
    }
}

/// A message as the wire carries it: what the view draws and what the model
/// said, without the seal the provider checks its cached prefix against.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedMessage {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<Call>,
    /// The call a tool message answers, so a view pairs the two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResult>,
    /// A user message the harness sent from the config, not one typed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Media>,
}
impl From<&Message> for RecordedMessage {
    fn from(message: &Message) -> Self {
        Self {
            role: message.role,
            content: message.content.clone(),
            tool_calls: message.tool_calls.clone(),
            tool_call_id: message.tool_call_id.clone(),
            result: message.result.clone(),
            prompt: message.prompt,
            files: message.files.clone(),
        }
    }
}

/// A policy decision as the wire carries it: the call it decided, what the
/// call asked (bounded as the record bounds it), which rule decided, and the
/// answer. The rule's number and the profile of a child it names stay in the
/// log.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedPolicy {
    pub tool_call_id: String,
    /// A shell call's command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// An `mcp` call's server, tool, and arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpRecord>,
    pub decision: Option<Action>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub approval: Option<Approval>,
}
impl From<&PolicyRecord> for RecordedPolicy {
    fn from(policy: &PolicyRecord) -> Self {
        Self {
            tool_call_id: policy.tool_call_id.clone(),
            command: policy.command.clone(),
            mcp: policy.mcp.clone(),
            decision: policy.decision,
            why: policy.why.clone(),
            approval: policy.approval,
        }
    }
}

/// What `/name`, `/profile`, or `/effort` set. The launcher its commands run
/// through stays in the authority: it is a program and its arguments, not
/// something a view shows.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedSettings {
    pub name: Option<String>,
    pub profile: String,
    pub effort: Option<Effort>,
}
impl From<&Settings> for RecordedSettings {
    fn from(settings: &Settings) -> Self {
        Self {
            name: settings.name.clone(),
            profile: settings.profile.clone(),
            effort: settings.effort,
        }
    }
}

/// One HTTP exchange as the wire carries it: its own numbers, its token counts
/// and speeds, the retry that follows it, and the replies whose thinking did
/// not go back. The failure's `detail` and `at` and the request body's hash
/// stay in the authority.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedAttempt {
    pub attempt: u32,
    pub http_status: u16,
    pub error: Option<String>,
    pub bytes: usize,
    pub ms: u64,
    pub retry_ms: Option<u64>,
    pub output_ms: Option<[u64; 2]>,
    pub answer_ms: Option<[u64; 2]>,
    pub usage: Option<Usage>,
    pub timings: Option<Speed>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unsent_thinking: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd_estimate: Option<f64>,
}
impl From<&Attempt> for RecordedAttempt {
    fn from(attempt: &Attempt) -> Self {
        Self {
            attempt: attempt.attempt,
            http_status: attempt.http_status,
            error: attempt.error.clone(),
            bytes: attempt.bytes,
            ms: attempt.ms,
            retry_ms: attempt.retry_ms,
            output_ms: attempt.output_ms,
            answer_ms: attempt.answer_ms,
            usage: attempt.usage,
            timings: attempt.timings,
            unsent_thinking: attempt.unsent_thinking,
            cost_usd_estimate: attempt.cost_usd_estimate,
        }
    }
}
fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// A turn's end as the wire carries it: what it reported, in one line, and how
/// long it took. Where in lh the error was made stays with the error itself.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Done {
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Total invocation duration, including preflight, in milliseconds.
    pub ms: u64,
    /// Actual wall-clock completion time in Unix milliseconds; tracing only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
}
impl Done {
    /// The fields of a `done` record, or `None` for any other record.
    pub fn of_record(record: &Record) -> Option<Self> {
        let Record::Done {
            outcome,
            error,
            detail,
            ms,
            at_ms,
            ..
        } = record
        else {
            return None;
        };
        Some(Self {
            outcome: *outcome,
            error: error.clone(),
            detail: detail.clone(),
            ms: *ms,
            at_ms: *at_ms,
        })
    }
}

/// A run that ended, when the log's own `Done` cannot say it, as the wire
/// carries it: the run, its outcome or the error's name, and the `Done` the
/// turn built. The record behind it and the local diagnostic, with its pretty
/// facts and reopen path, stay native.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Failed {
    pub run: u64,
    pub recorded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<Done>,
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
}
impl Failed {
    /// What a view is told of the run that ended: its outcome, the error's
    /// name, and the `Done` the turn built, when the log holds none.
    pub fn of(failure: &AuthorityFailure) -> Self {
        Self {
            run: failure.run,
            recorded: failure.recorded,
            done: failure.done.as_ref().and_then(Done::of_record),
            outcome: failure.outcome,
            error: failure.error.clone(),
        }
    }
}

/// One live line as the wire carries it. Reasoning text never crosses: the
/// transcript shows no thinking, so the delta keeps only its presence, which
/// is what the activity word reads. Every other line arrives as the authority
/// wrote it.
pub fn redact(live: &Live) -> Live {
    match live {
        Live::State { name } => Live::State { name: *name },
        Live::Delta {
            kind,
            content,
            elapsed_ms,
        } => Live::Delta {
            kind: *kind,
            content: match kind {
                Chunk::Text => content.clone(),
                Chunk::Reasoning => String::new(),
            },
            elapsed_ms: *elapsed_ms,
        },
        Live::Note { content, level } => Live::Note {
            content: content.clone(),
            level: *level,
        },
        Live::Compacted { removed, failure } => Live::Compacted {
            removed: *removed,
            failure: failure.clone(),
        },
        Live::TurnEnd {
            disposition,
            done_at,
        } => Live::TurnEnd {
            disposition: *disposition,
            done_at: *done_at,
        },
    }
}

/// Bytes of one reply's provider state.
const REPLAY_LIMIT: usize = 2 * 1024 * 1024;
/// Items of one reply's provider state.
const ITEM_LIMIT: usize = 64;
/// Whether a reply's provider state is within both limits.
fn bounded(items: &[Value]) -> bool {
    items.len() <= ITEM_LIMIT && crate::json::encode(&items, REPLAY_LIMIT).is_ok()
}
/// Append provider text within `limit` bytes.
fn append(out: &mut String, text: &str, limit: usize) -> Result<()> {
    if text.len() > limit.saturating_sub(out.len()) {
        return Err(Error::new("ResponseLimit"));
    }
    out.push_str(text);
    Ok(())
}
/// The item index a stream event names under `key`, within the item limit.
fn index(value: &Value, key: &str) -> Result<usize> {
    crate::json::field(value, key)?
        .as_u64()
        .filter(|&i| i < ITEM_LIMIT as u64)
        .map(|i| i as usize)
        .ok_or(Error::new("InvalidResponseIndex"))
}
/// A reply with its provider state, and the readable reasoning in it.
fn sealed(mut message: Message, replay: Replay) -> Result<Message> {
    message.reasoning = summary(&replay).filter(|text| !text.is_empty());
    let long = |text: &String| text.len() > crate::conversation::TEXT_LIMIT;
    if message.reasoning.as_ref().is_some_and(long) {
        return Err(Error::new("ResponseLimit"));
    }
    message.provider_state = Some(replay);
    Ok(message)
}
/// A reply's state must say exactly what its message says, as `assemble`
/// reads it, or be reasoning an edit kept, as `edit` checks it.
fn replays(
    message: &Message,
    edit: impl Fn(&[Value]) -> Option<bool>,
    assemble: impl Fn(&[Value]) -> Result<Message>,
) -> Result<()> {
    let Some(replay) = &message.provider_state else {
        return Ok(());
    };
    let incompatible = || Error::new("IncompatibleContinuation");
    if message.role != Role::Assistant {
        return Err(incompatible());
    }
    // `Some` when the state is only reasoning: whether it is whole.
    if let Some(whole) = edit(&replay.output) {
        return match whole && !replay.output.is_empty() && bounded(&replay.output) {
            true => Ok(()),
            false => Err(incompatible()),
        };
    }
    let rebuilt = assemble(&replay.output).map_err(|_| incompatible())?;
    if rebuilt.content != message.content || rebuilt.tool_calls != message.tool_calls {
        return Err(incompatible());
    }
    Ok(())
}

/// What a request sends before a message, hashed as the request is built:
/// the tools, then each message as encoded. Signed thinking is valid only
/// after the very prefix it came after, so a reply records the hash of its
/// whole request (`Replay::prefix`), and a later request sends its thinking
/// back only while the hash before it still matches. An edit, a compaction,
/// or new tools or instructions change the hash for every reply after them.
///
/// The hash is a chain: each value's digest covers the one before it, so
/// checking every reply of a request costs one pass over its bytes.
#[derive(Clone)]
pub struct Prefix {
    digest: Digest,
    chain: [u8; 32],
}
impl Prefix {
    pub fn new(tools: &Value, digest: Digest) -> Self {
        let chain = digest(&serde_json::to_vec(tools).expect("a JSON value encodes"));
        Self { digest, chain }
    }
    pub fn add(&mut self, value: &Value) {
        let mut bytes = self.chain.to_vec();
        serde_json::to_writer(&mut bytes, value).expect("a JSON value encodes");
        self.chain = (self.digest)(&bytes);
    }
    /// Lowercase hex.
    pub fn hash(&self) -> String {
        hex(&self.chain)
    }
    /// Whether `replay` came right after this prefix.
    pub fn holds(&self, replay: &Replay) -> bool {
        replay.prefix.as_deref() == Some(self.hash().as_str())
    }
}

/// Where a request goes and what it carries besides the tools and the
/// conversation. `cache_key` routes every turn of a session to the same
/// prompt cache, where the wire has one; `cache_ttl` is how long Claude keeps
/// it; `reasoning` is how the backend wants a reply's thinking named back.
#[derive(Clone, Copy, Default)]
pub struct Target<'a> {
    pub endpoint: &'a str,
    pub model: &'a str,
    pub max_tokens: Option<u32>,
    pub effort: Option<Effort>,
    pub cache_key: &'a str,
    pub cache_ttl: CacheTtl,
    pub reasoning: Reasoning,
}
/// A request body, without `extra_body`, and what its reply records of it.
#[derive(Debug)]
pub struct Request {
    pub body: Value,
    /// The `Prefix` hash of all it sends, where the wire checks thinking
    /// against one.
    pub prefix: Option<String>,
    /// Replies whose reasoning this request leaves out: a seal that does not
    /// go, or, on Claude, thinking after a changed prefix. Chat counts a reply
    /// after a changed prefix only when it has no reasoning text, since the
    /// text goes instead.
    pub unsent: usize,
}
/// Checks a recorded message's provider state, if it has one: Responses'
/// output items, chat's `reasoning_details`, or Claude's content blocks, by
/// the wire that wrote it.
pub fn check(message: &Message) -> Result<()> {
    let Some(replay) = &message.provider_state else {
        return Ok(());
    };
    match replay.wire {
        Wire::OpenaiResponses => responses::validate_replay(message),
        Wire::ChatCompletions => chat::validate_replay(message),
        Wire::AnthropicMessages => anthropic::validate_replay(message),
    }
}
/// The request side of a wire.
impl Wire {
    /// The request body to `to`. `digest` hashes the prefix and the call IDs
    /// Claude cannot take as they are.
    pub fn request(
        self,
        to: &Target,
        tools: Vec<Value>,
        messages: &[Message],
        urls: &mut Urls,
        digest: Digest,
    ) -> Result<Request> {
        let &Target {
            endpoint,
            model,
            max_tokens,
            effort,
            cache_key,
            ..
        } = to;
        // Whether each message's seal goes, worked out once. One that does
        // not is left out: the reply goes as its text, reasoning, and calls.
        let seals: Vec<bool> = (messages.iter())
            .map(|m| seals(self, endpoint, model, m))
            .collect();
        let unsent = (messages.iter().zip(&seals))
            .filter(|(m, sealed)| !**sealed && drops(self, m))
            .count();
        let left = |(m, sealed): (&Message, &bool)| m.provider_state.is_some() && !sealed;
        let messages: Cow<[Message]> = match messages.iter().zip(&seals).any(left) {
            false => Cow::Borrowed(messages),
            true => (messages.iter().zip(&seals))
                .map(|(m, sealed)| {
                    let mut m = m.clone();
                    if !sealed {
                        m.provider_state = None;
                    }
                    m
                })
                .collect(),
        };
        let mut request = match self {
            Self::ChatCompletions => chat::request(to, tools, &messages, urls, digest)?,
            Self::OpenaiResponses => {
                let mut body =
                    responses::request(model, tools, &messages, urls, max_tokens, effort)?;
                body["prompt_cache_key"] = cache_key.into();
                Request {
                    body,
                    prefix: None,
                    unsent: 0,
                }
            }
            Self::AnthropicMessages => anthropic::request(to, tools, &messages, urls, digest)?,
        };
        request.unsent += unsent;
        Ok(request)
    }
    /// Body fields the harness writes itself: those of a request with every
    /// option set. `extra_body` may not replace them.
    pub fn reserved(self, key: &str) -> bool {
        let effort = Some(Effort::High);
        let system = Message::text(Role::System, "-".into());
        let to = Target {
            max_tokens: Some(1),
            effort,
            ..Target::default()
        };
        // Only the keys matter here, not what the prefix hashes to.
        let digest: Digest = |_| [0; 32];
        let body = self.request(
            &to,
            vec![json!({})],
            &[system],
            &mut Urls::default(),
            digest,
        );
        body.is_ok_and(|request| request.body.get(key).is_some())
    }
}

/// Whether `message`'s seal, the provider's own copy, goes in a request
/// to `endpoint` and `model`: only to the endpoint and wire that wrote it,
/// except on Claude only to the same model, only while the reasoning still
/// says what the seal does, and only while the seal still matches the
/// reply's text and calls (`check`). Claude's API keeps what another model
/// can read. Whether the prefix holds is checked as each wire builds the
/// request.
fn seals(wire: Wire, endpoint: &str, model: &str, message: &Message) -> bool {
    let Some(replay) = &message.provider_state else {
        return false;
    };
    // Chat's details do not say their text; an edit clears them (`edited` gives none).
    let said = (replay.wire == Wire::ChatCompletions)
        || summary(replay).unwrap_or_default() == message.reasoning.as_deref().unwrap_or("");
    replay.endpoint == endpoint
        && replay.wire == wire
        && (wire == Wire::AnthropicMessages || replay.model == model)
        && said
        && check(message).is_ok()
}
/// Whether `message` loses reasoning when its seal does not go: Responses
/// and Claude send reasoning only in their own seal, so every other reply
/// with reasoning counts. Chat sends reasoning as text, so only a sealed
/// reply with no reasoning text counts.
fn drops(wire: Wire, message: &Message) -> bool {
    let sealed = (message.provider_state.as_ref())
        .is_some_and(|r| r.wire == Wire::ChatCompletions || summary(r).is_some());
    match wire {
        Wire::ChatCompletions => sealed && message.reasoning.is_none(),
        _ => sealed || message.reasoning.is_some(),
    }
}
/// The readable reasoning a reply's state holds: `None` without any, empty
/// when the provider hid all of it.
pub fn summary(replay: &Replay) -> Option<String> {
    match replay.wire {
        Wire::OpenaiResponses => responses::summary(replay),
        Wire::AnthropicMessages => anthropic::summary(replay),
        Wire::ChatCompletions => None,
    }
}

/// A decoded reply.
#[derive(Debug)]
pub struct ModelResult {
    pub message: Message,
    pub usage: Option<Usage>,
    /// What the server timed; the turn adds what it measured.
    pub speed: Speed,
    pub replaced: Replaced,
}
/// Calls whose arguments `conversation::repair` replaced: ID, and why.
pub type Replaced = Vec<(String, String)>;

/// What a model stream means, one event at a time.
pub trait Decode {
    /// Bytes in the largest event.
    const LIMIT: usize;
    /// Takes one event. True at the stream's end marker.
    fn event(&mut self, event: Event) -> Result<bool>;
    /// Discard output and drain accounting to the protocol's terminal marker.
    /// Unlike `event`, this never assembles or repairs an assistant message.
    fn accounting(&mut self, event: Event) -> Result<bool>;
    /// Whether ordinary decoding saw its protocol's terminal marker. A
    /// caller must separately require successful trailing transport framing.
    fn terminal(&self) -> bool;
    /// Metering observed so far, independently of a usable assistant message.
    fn usage(&self) -> Result<Option<Usage>>;
    /// The text and reasoning streamed so far.
    fn shown(&self) -> (&str, &str);
    /// Bytes streamed so far: of the answer (text and tool arguments), and of
    /// reasoning. They time the decode rate.
    fn streamed(&self) -> (usize, usize);
    /// The reply, once the end marker was seen.
    fn result(&self) -> Result<ModelResult>;
    /// The `message` of an error the provider streamed, if it gave one.
    fn failure(&self) -> Option<&str>;
}
/// Feeds `input`'s events to `decoder` up to its end marker, calling `each`
/// after every event.
pub fn decode<D: Decode>(
    decoder: &mut D,
    input: impl BufRead,
    each: &mut dyn FnMut(&D) -> Result<()>,
) -> Result<()> {
    let mut events = Events::new(input, D::LIMIT);
    while let Some(event) = events.event()? {
        let done = decoder.event(event)?;
        each(decoder)?;
        if done {
            return events.finish();
        }
    }
    Ok(())
}

/// Drains discarded output through terminal accounting, including the trailing
/// transport framing. EOF without a protocol terminator is never a refresh.
pub fn account<D: Decode>(decoder: &mut D, input: impl BufRead) -> Result<()> {
    let mut events = Events::new(input, D::LIMIT);
    while let Some(event) = events.event()? {
        if decoder.accounting(event)? {
            return events.finish();
        }
    }
    Err(Error::new("IncompleteStream"))
}

/// Bytes one refresh body may take: replay material is kept up to an hour
/// per session, so not inference's whole limit.
pub const WARM_LIMIT: usize = 16 * 1024 * 1024;

/// The refresh that keeps `body`'s prompt cache warm: the same request with
/// only its output cap at one token. A cap alias or budget thinking it
/// cannot replay safely refuses the refresh, never the request. `body` is
/// left as it was.
pub fn warm_body(wire: Wire, body: &mut Value) -> Result<Vec<u8>> {
    let cap = match wire {
        Wire::ChatCompletions | Wire::AnthropicMessages => "max_tokens",
        Wire::OpenaiResponses => "max_output_tokens",
    };
    let aliases = [
        "max_tokens",
        "max_completion_tokens",
        "max_output_tokens",
        "max_new_tokens",
    ];
    if aliases
        .iter()
        .any(|key| *key != cap && body.get(*key).is_some())
    {
        return Err(Error::new("UnsafeWarmCap"));
    }
    if wire == Wire::AnthropicMessages {
        anthropic::check_warming(body)?;
    }
    let Some(fields) = body.as_object_mut() else {
        return Err(Error::new("InvalidWarmRequest"));
    };
    if fields.get("stream").and_then(Value::as_bool) != Some(true) {
        return Err(Error::new("InvalidWarmRequest"));
    }
    let old = fields.insert(cap.into(), 1.into());
    let bytes = crate::json::encode(&*fields, WARM_LIMIT);
    match old {
        Some(old) => fields.insert(cap.into(), old),
        None => fields.remove(cap),
    };
    bytes.map_err(|_| Error::new("WarmRequestLimit"))
}

/// Decodes `input`, read `width` bytes at a time.
#[cfg(test)]
pub(crate) fn feed<D: Decode>(decoder: &mut D, input: &[u8], width: usize) -> Result<()> {
    let input = std::io::BufReader::with_capacity(width, input);
    decode(decoder, input, &mut |_| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_warm_body_changes_only_the_cap_and_leaves_the_request_as_it_was() {
        for wire in Wire::ALL {
            let cap = match wire {
                Wire::OpenaiResponses => "max_output_tokens",
                _ => "max_tokens",
            };
            for set in [Some(8192), None] {
                let mut body = json!({"model":"m","stream":true,"input":[1,2],
                    "metadata":{"user_id":"u"},"temperature":0.7});
                if let Some(set) = set {
                    body[cap] = set.into();
                }
                let before = body.clone();
                let warm = warm_body(wire, &mut body).unwrap();
                assert_eq!(body, before, "{wire:?}");
                let mut expected = before.clone();
                expected[cap] = 1.into();
                assert_eq!(serde_json::from_slice::<Value>(&warm).unwrap(), expected);
            }
        }
    }

    #[test]
    fn cap_aliases_budget_thinking_and_unstreamed_bodies_are_never_replayed() {
        for wire in Wire::ALL {
            let other = match wire {
                Wire::OpenaiResponses => "max_tokens",
                _ => "max_output_tokens",
            };
            for alias in ["max_completion_tokens", "max_new_tokens", other] {
                let mut body = json!({"stream":true});
                body[alias] = 8192.into();
                let error = warm_body(wire, &mut body).unwrap_err();
                assert_eq!(error.name(), "UnsafeWarmCap", "{wire:?} {alias}");
            }
            for body in [json!({"stream":false}), json!({}), json!([])] {
                let error = warm_body(wire, &mut body.clone()).unwrap_err();
                assert_eq!(error.name(), "InvalidWarmRequest");
            }
            let mut large = json!({"stream":true,"input":"x".repeat(WARM_LIMIT)});
            let error = warm_body(wire, &mut large).unwrap_err();
            assert_eq!(error.name(), "WarmRequestLimit");
        }
        for thinking in [
            json!({"type":"enabled","budget_tokens":1024}),
            json!({"type":"adaptive","budget_tokens":1024}),
            json!({"type":"unknown"}),
            json!(null),
        ] {
            let mut body = json!({"stream":true,"thinking":thinking});
            let error = warm_body(Wire::AnthropicMessages, &mut body).unwrap_err();
            assert_eq!(error.name(), "UnsafeWarmThinking");
        }
        let mut adaptive = json!({"stream":true,"thinking":{"type":"adaptive"}});
        assert!(warm_body(Wire::AnthropicMessages, &mut adaptive).is_ok());
    }

    /// A sealed reply of `wire` holding `output`, with `reasoning` as its text.
    fn replay(wire: Wire, output: Vec<Value>, reasoning: &str, prefix: Option<&str>) -> Replay {
        let mut message = crate::conversation::Message::text(
            crate::conversation::Role::Assistant,
            "answer".into(),
        );
        message.reasoning = Some(reasoning.into());
        let mut replay = Replay::new(wire, output);
        replay.endpoint = "https://a".into();
        replay.model = "m".into();
        replay.prefix = prefix.map(Into::into);
        replay
    }

    #[test]
    fn an_effort_names_itself_leads_with_the_default_and_parses_its_own_labels() {
        assert_eq!(Effort::ALL.len(), 8);
        assert_eq!(Effort::ANTHROPIC.len(), 6);
        // No `Default` impl: an absent effort is omitted, not sent.
        // Only Claude's vocabulary leaves out `none` and `minimal`.
        assert!(!Effort::ANTHROPIC.contains(&Effort::Disabled));
        for effort in Effort::ALL {
            assert_eq!(Effort::parse(effort.label()), Some(effort));
        }
        assert_eq!(Effort::parse("xhigh"), Some(Effort::XHigh));
        assert_eq!(Effort::parse("XHigh"), None);
        assert_eq!(Effort::parse(""), None);
        // `default` sends nothing; every other effort sends its own label.
        assert_eq!(Effort::Default.wire(), None);
        assert_eq!(Effort::Disabled.wire(), Some("none"));
        assert_eq!(Effort::Max.wire(), Some("max"));
        assert_eq!(Wire::AnthropicMessages.efforts(), &Effort::ANTHROPIC);
        assert_eq!(Wire::ChatCompletions.efforts(), &Effort::ALL);
    }

    #[test]
    fn the_written_names_are_the_ones_providers_and_profiles_use() {
        let effort = |effort: Effort| serde_json::to_string(&effort).unwrap();
        assert_eq!(effort(Effort::Disabled), "\"none\"");
        assert_eq!(effort(Effort::Default), "\"default\"");
        assert_eq!(effort(Effort::XHigh), "\"xhigh\"");
        assert_eq!(effort(Effort::Minimal), "\"minimal\"");
        assert_eq!(
            serde_json::from_str::<Effort>("\"xhigh\"").unwrap(),
            Effort::XHigh
        );
        assert_eq!(
            serde_json::to_string(&CacheTtl::FiveMinutes).unwrap(),
            "\"5m\""
        );
        assert_eq!(serde_json::to_string(&CacheTtl::OneHour).unwrap(), "\"1h\"");
        assert_eq!(CacheTtl::default(), CacheTtl::OneHour);
        assert_eq!(
            serde_json::from_str::<CacheTtl>("\"5m\"").unwrap(),
            CacheTtl::FiveMinutes
        );
        let wire = |wire: Wire| serde_json::to_string(&wire).unwrap();
        assert_eq!(wire(Wire::ChatCompletions), "\"chat_completions\"");
        assert_eq!(wire(Wire::OpenaiResponses), "\"openai_responses\"");
        assert_eq!(wire(Wire::AnthropicMessages), "\"anthropic_messages\"");
        assert_eq!(Wire::default(), Wire::ChatCompletions);
    }

    #[test]
    fn a_replys_reasoning_goes_in_the_field_its_backend_reads() {
        assert_eq!(Reasoning::default(), Reasoning::Text);
        assert_eq!(Reasoning::Text.field(), "reasoning");
        assert_eq!(Reasoning::Content.field(), "reasoning_content");
    }

    #[test]
    fn an_edit_keeps_the_reasoning_items_that_still_say_what_they_did() {
        // Chat keeps none.
        assert_eq!(
            Wire::ChatCompletions.edited(&replay(Wire::ChatCompletions, vec![], "t", None)),
            None
        );
        // Responses keeps its reasoning items, and nothing else.
        let items = vec![
            json!({"type":"reasoning","id":"r","summary":[{"type":"summary_text","text":"t"}],"encrypted_content":"opaque-synthetic"}),
            json!({"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"answer"}]}),
        ];
        let kept = Wire::OpenaiResponses
            .edited(&replay(Wire::OpenaiResponses, items, "t", Some("p")))
            .unwrap();
        assert_eq!(kept.output.len(), 1);
        assert_eq!(kept.output[0]["type"], "reasoning");
        assert_eq!(
            (kept.endpoint.as_str(), kept.model.as_str()),
            ("https://a", "m")
        );
        // Responses keeps no prefix: the seal is checked against the text.
        assert_eq!(kept.prefix, None);
        // Nothing is kept when the items are not reasoning: no seal at all.
        let text = vec![json!({"type":"message","id":"m"})];
        assert_eq!(
            Wire::OpenaiResponses.edited(&replay(Wire::OpenaiResponses, text, "t", None)),
            None
        );
        // Claude keeps the thinking blocks that lead its output, and with
        // them the prefix they went after.
        let blocks = vec![
            json!({"type":"thinking","thinking":"thought-synthetic","signature":"sig-synthetic"}),
            json!({"type":"redacted_thinking","data":"redacted-synthetic"}),
            json!({"type":"text","text":"answer"}),
        ];
        let kept = Wire::AnthropicMessages
            .edited(&replay(Wire::AnthropicMessages, blocks, "t", Some("p")))
            .unwrap();
        assert_eq!(kept.output.len(), 2);
        assert_eq!(kept.prefix.as_deref(), Some("p"));
        // Thinking after the answer is not the reply's seal.
        let late = vec![
            json!({"type":"text","text":"answer"}),
            json!({"type":"thinking","thinking":"thought-synthetic","signature":"sig-synthetic"}),
        ];
        assert_eq!(
            Wire::AnthropicMessages.edited(&replay(Wire::AnthropicMessages, late, "t", None)),
            None
        );
    }
}

/// The wire's promises, as tests: what crosses, what never does, and the tags a
/// second front end decodes.
#[cfg(test)]
mod recorded_tests {
    use super::*;
    use crate::{
        authority::Diagnostic,
        conversation::{Skip, Status, ToolResult},
        event::AuthorityEvent,
        json::Int,
        live::Level,
        live::{Disposition, Phase},
        media::Kind as MediaKind,
        record::{Entry, Failure, Frame},
        trace::{Build, Origin, Trace},
    };
    use serde_json::json;

    const SECRET: &str = "synthetic-secret-0123456789";

    /// A reply with everything the wire must drop: the provider's seal, the
    /// prefix it was checked against, and the readable reasoning.
    fn sealed() -> Message {
        let mut message = Message::text(Role::Assistant, "answer".into());
        message.tool_calls = vec![Call::shell("call-1".into(), "{\"command\":\"ls\"}".into())];
        message.reasoning = Some(SECRET.into());
        message.provider_state = Some(Replay {
            output: vec![json!({"type": "reasoning", "encrypted_content": SECRET})],
            endpoint: "https://provider.invalid".into(),
            wire: Wire::OpenaiResponses,
            model: "m".into(),
            prefix: Some(SECRET.into()),
        });
        message
    }
    fn usage() -> Usage {
        Usage {
            prompt_tokens: 11,
            completion_tokens: 3,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        }
    }
    /// An exchange whose failure detail, place, and body hash are all secret.
    fn attempt() -> Attempt {
        Attempt {
            attempt: 1,
            http_status: 200,
            error: None,
            detail: Some(SECRET.into()),
            at: Some(SECRET.into()),
            bytes: 12,
            ms: 34,
            retry_ms: Some(500),
            output_ms: Some([0, 10]),
            answer_ms: Some([2, 9]),
            usage: Some(usage()),
            timings: None,
            body_sha256: "0123456789abcdef".into(),
            unsent_thinking: 3,
            cost_usd_estimate: Some(0.5),
        }
    }
    /// A traced turn: the build, the limits, and where a child came from, which
    /// carries the secret here.
    fn trace() -> Trace {
        Trace {
            build: Build {
                version: "0.0.0".into(),
                revision: None,
                dirty: None,
            },
            cost: None,
            retry_max: Int(4),
            idle_timeout_s: Int(120),
            command_timeout_s: Int(120),
            command_output_bytes: Int(65536),
            max_running_agents: Int(4),
            compact_threshold: None,
            origin: Some(Origin {
                turn: 0,
                tool_call_id: SECRET.into(),
                parent_bytes: 1,
            }),
        }
    }
    /// A frame whose instructions and tools both hold the secret.
    fn frame() -> Frame {
        Frame {
            endpoint: "https://provider.invalid/v1".into(),
            wire: Wire::ChatCompletions,
            model: "m".into(),
            effort: None,
            max_tokens: Some(1024),
            instructions: format!("you are {SECRET}"),
            tools: vec![json!({"name": SECRET, "description": SECRET})],
            extra_body: None,
            cache_ttl: None,
        }
    }
    /// Every variant of `Record`, so the table is checked against the log and
    /// not against whatever a test happened to build.
    fn records() -> Vec<Record> {
        vec![
            Record::Message { message: sealed() },
            Record::Policy(PolicyRecord {
                tool_call_id: "call-1".into(),
                command: Some("ls".into()),
                mcp: None,
                agent: None,
                decision: Some(Action::Allow),
                rule: Some(1),
                why: None,
                approval: None,
            }),
            Record::Edit {
                messages: vec![
                    Entry::New(Box::new(Message::text(Role::User, SECRET.into()))),
                    Entry::Keep(0),
                ],
            },
            Record::Frame(frame()),
            Record::Settings(Settings {
                name: Some("own".into()),
                profile: "work".into(),
                effort: Some(Effort::Low),
                environment: None,
            }),
            Record::Started { at_ms: 7 },
            Record::Attempt(attempt()),
            Record::Trace(trace()),
            Record::Child {
                name: "kid".into(),
                profile: SECRET.into(),
            },
            Record::Done {
                outcome: None,
                error: Some("RemoteTurnFailed".into()),
                detail: Some("boom".into()),
                at: Some(SECRET.into()),
                ms: 99,
                at_ms: Some(1000),
            },
            Record::Warm(Warm {
                at_ms: 1001,
                phase: crate::warming::Phase::Idle,
                source: 99,
                exchange: attempt(),
            }),
        ]
    }

    #[test]
    fn every_record_has_a_wire_form_or_stays_in_the_authority() {
        let mapped: Vec<Option<Recorded>> = records().iter().map(Recorded::from_record).collect();
        assert_eq!(mapped.len(), 11);
        assert!(matches!(mapped[0], Some(Recorded::Message { .. })));
        assert!(matches!(mapped[1], Some(Recorded::Policy(_))));
        assert!(matches!(mapped[2], Some(Recorded::Edit { rewound: 2 })));
        assert!(
            mapped[3].is_none(),
            "the frame names the endpoint and tools"
        );
        assert!(matches!(mapped[4], Some(Recorded::Settings(_))));
        assert!(matches!(mapped[5], Some(Recorded::Started { at_ms: 7 })));
        assert!(matches!(mapped[6], Some(Recorded::Attempt(_))));
        assert!(mapped[7].is_none(), "the trace names the build and origin");
        assert!(matches!(mapped[8], Some(Recorded::Child { .. })));
        assert!(matches!(mapped[9], Some(Recorded::Done(_))));
        assert!(matches!(mapped[10], Some(Recorded::Warm(_))));
        assert_eq!(
            mapped.iter().filter(|recorded| recorded.is_some()).count(),
            9
        );
    }

    #[test]
    fn no_secret_crosses_in_a_record_or_in_the_event_that_carries_it() {
        let (mut wire, mut events) = (String::new(), String::new());
        for record in records() {
            let Some(recorded) = Recorded::from_record(&record) else {
                continue;
            };
            wire.push_str(&serde_json::to_string(&recorded).unwrap());
            let event = AuthorityEvent::Recorded {
                at: 1,
                record: recorded,
            };
            events.push_str(&serde_json::to_string(&event).unwrap());
        }
        for name in [
            SECRET,
            "provider_state",
            "body_sha256",
            "instructions",
            "diagnostic",
            "\"at\":",
        ] {
            assert!(!wire.contains(name), "{name} reached the wire");
        }
        // The event adds the log offset it was read at, and nothing else.
        assert!(events.contains("\"at\":1"));
        assert!(!events.contains(SECRET));
        assert!(!events.contains("provider_state"));
    }

    #[test]
    fn warming_redacts_exchange_secrets_and_round_trips_its_accounting() {
        let record = Record::Warm(Warm {
            at_ms: 1001,
            phase: crate::warming::Phase::Streaming,
            source: 99,
            exchange: attempt(),
        });
        let value = serde_json::to_value(Recorded::from_record(&record).unwrap()).unwrap();
        let exchange = &value["exchange"];
        assert!(exchange.get("detail").is_none());
        assert!(exchange.get("at").is_none());
        assert!(exchange.get("body_sha256").is_none());
        let Recorded::Warm(warm) = serde_json::from_value(value).unwrap() else {
            panic!("expected warm record");
        };
        assert_eq!(warm.at_ms, 1001);
        assert_eq!(warm.source, 99);
        assert_eq!(warm.exchange.usage, Some(usage()));
        assert_eq!(warm.exchange.cost_usd_estimate, Some(0.5));
    }

    #[test]
    fn an_attempt_carries_its_counts_and_no_detail_place_or_body_hash() {
        let recorded = Recorded::from_record(&Record::Attempt(attempt())).unwrap();
        assert_eq!(
            serde_json::to_value(&recorded).unwrap(),
            json!({
                "type": "attempt",
                "attempt": 1,
                "http_status": 200,
                "error": null,
                "bytes": 12,
                "ms": 34,
                "retry_ms": 500,
                "output_ms": [0, 10],
                "answer_ms": [2, 9],
                "usage": {"prompt_tokens": 11, "completion_tokens": 3},
                "timings": null,
                "unsent_thinking": 3,
                "cost_usd_estimate": 0.5,
            })
        );
    }

    #[test]
    fn a_message_carries_the_result_it_answers_and_never_the_seal() {
        let mut tool = Message::text(Role::Tool, "out".into());
        tool.tool_call_id = Some("call-1".into());
        tool.result = Some(ToolResult {
            status: Status::Exited,
            reason: Some(Skip::NotRun),
            exit_code: Some(0),
            signal: None,
            output_bytes: 3,
            elapsed_ms: Some(1),
            artifact: Some("artifact-0123456789abcdef".into()),
            error: None,
        });
        tool.files = vec![Media {
            kind: MediaKind::Png,
            bytes: 3,
            width: 1,
            height: 1,
            sha256: "0011223344556677".into(),
            name: None,
        }];
        let value = serde_json::to_value(
            Recorded::from_record(&Record::Message { message: tool }).unwrap(),
        )
        .unwrap();
        assert_eq!(value["type"], json!("message"));
        assert_eq!(value["message"]["role"], json!("tool"));
        assert_eq!(value["message"]["tool_call_id"], json!("call-1"));
        assert_eq!(value["message"]["result"]["status"], json!("exited"));
        assert_eq!(value["message"]["result"]["reason"], json!("not_run"));
        assert_eq!(value["message"]["files"][0]["type"], json!("image/png"));
        // A sealed reply keeps its text and its calls, and neither the seal
        // nor the reasoning it was built from.
        let value = serde_json::to_value(
            Recorded::from_record(&Record::Message { message: sealed() }).unwrap(),
        )
        .unwrap();
        assert_eq!(value["message"]["content"], json!("answer"));
        assert_eq!(
            value["message"]["tool_calls"][0]["function"]["name"],
            json!("shell")
        );
        assert!(value["message"].get("provider_state").is_none());
        assert!(value["message"].get("reasoning").is_none());
    }

    #[test]
    fn the_bounded_fields_cross_and_the_host_ones_do_not() {
        // A policy keeps the call, its command, the decision, and the answer;
        // the rule that decided and the child profile stay home.
        let policy = PolicyRecord {
            tool_call_id: "call-1".into(),
            command: Some("ls".into()),
            mcp: None,
            agent: Some("kid".into()),
            decision: Some(Action::Ask),
            rule: Some(7),
            why: None,
            approval: Some(Approval::AllowOnce),
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&Record::Policy(policy)).unwrap()).unwrap(),
            json!({
                "type": "policy",
                "tool_call_id": "call-1",
                "command": "ls",
                "decision": "ask",
                "approval": "allow_once",
            })
        );
        // A settings record keeps no launcher: it is a program, not a label.
        let settings = Settings {
            name: Some("own".into()),
            profile: "work".into(),
            effort: Some(Effort::Low),
            environment: Some(crate::argv::Argv::try_from(vec![SECRET.to_owned()]).unwrap()),
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&Record::Settings(settings)).unwrap())
                .unwrap(),
            json!({"type": "settings", "name": "own", "profile": "work", "effort": "low"})
        );
        // An edit is the length it rewinds to, never the messages.
        let edit = Record::Edit {
            messages: vec![
                Entry::New(Box::new(Message::text(Role::User, SECRET.into()))),
                Entry::Keep(0),
            ],
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&edit).unwrap()).unwrap(),
            json!({"type": "edit", "rewound": 2})
        );
        // A child is its name; its profile is in the child's own log.
        let child = Record::Child {
            name: "kid".into(),
            profile: SECRET.into(),
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&child).unwrap()).unwrap(),
            json!({"type": "child", "name": "kid"})
        );
        // A done keeps the one-line detail and no place.
        let done = Record::Done {
            outcome: Some(Outcome::Completed),
            error: None,
            detail: Some("boom".into()),
            at: Some(SECRET.into()),
            ms: 99,
            at_ms: Some(1000),
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&done).unwrap()).unwrap(),
            json!({
                "type": "done",
                "outcome": "completed",
                "error": null,
                "detail": "boom",
                "ms": 99,
                "at_ms": 1000,
            })
        );
    }

    #[test]
    fn a_reasoning_delta_keeps_its_word_and_loses_its_text() {
        let reasoning = Live::Delta {
            kind: Chunk::Reasoning,
            content: SECRET.into(),
            elapsed_ms: Some(5),
        };
        assert_eq!(
            redact(&reasoning),
            Live::Delta {
                kind: Chunk::Reasoning,
                content: String::new(),
                elapsed_ms: Some(5),
            }
        );
        let event = AuthorityEvent::Live {
            at: 1,
            live: redact(&reasoning),
        };
        assert!(!serde_json::to_string(&event).unwrap().contains(SECRET));
        // Every other line crosses as the authority wrote it.
        let lines = [
            Live::State {
                name: Phase::Generating,
            },
            Live::Delta {
                kind: Chunk::Text,
                content: "answer".into(),
                elapsed_ms: None,
            },
            Live::Note {
                content: "dropped".into(),
                level: Level::Warning,
            },
            Live::Compacted {
                removed: 2,
                failure: Failure::default(),
            },
            Live::TurnEnd {
                disposition: Disposition::Done,
                done_at: Some(9),
            },
        ];
        for line in &lines {
            assert_eq!(&redact(line), line);
        }
    }

    #[test]
    fn a_failed_run_keeps_its_outcome_and_no_record_or_diagnostic() {
        let failure = AuthorityFailure {
            run: 3,
            recorded: false,
            done: Some(Record::Done {
                outcome: None,
                error: Some("RemoteTurnFailed".into()),
                detail: Some("boom".into()),
                at: Some(SECRET.into()),
                ms: 9,
                at_ms: Some(10),
            }),
            outcome: None,
            error: Some("RemoteTurnFailed".into()),
            diagnostic: Some(Diagnostic {
                report: SECRET.into(),
                files: None,
            }),
        };
        let failed = Failed::of(&failure);
        let bytes = serde_json::to_string(&failed).unwrap();
        assert!(!bytes.contains(SECRET));
        assert!(!bytes.contains("diagnostic"));
        assert_eq!(
            failed.done,
            Some(Done {
                outcome: None,
                error: Some("RemoteTurnFailed".into()),
                detail: Some("boom".into()),
                ms: 9,
                at_ms: Some(10),
            })
        );
        // A record that is not a done names nothing, and a failure the log
        // holds carries no record at all.
        assert_eq!(Done::of_record(&Record::Started { at_ms: 0 }), None);
        let held = AuthorityFailure {
            run: 4,
            recorded: true,
            done: None,
            outcome: Some(Outcome::Completed),
            error: None,
            diagnostic: None,
        };
        assert_eq!(Failed::of(&held).done, None);
    }

    #[test]
    fn the_recorded_tags_are_stable_and_every_record_round_trips() {
        let cases = vec![
            (
                Recorded::Message {
                    message: RecordedMessage::from(&Message::text(Role::User, "hi".into())),
                },
                "message",
            ),
            (
                Recorded::Policy(RecordedPolicy::from(&PolicyRecord {
                    tool_call_id: "call-1".into(),
                    command: None,
                    mcp: Some(McpRecord {
                        server: "s".into(),
                        tool: Some("t".into()),
                        arguments: None,
                    }),
                    agent: None,
                    decision: None,
                    rule: None,
                    why: None,
                    approval: None,
                })),
                "policy",
            ),
            (Recorded::Edit { rewound: 0 }, "edit"),
            (
                Recorded::Settings(RecordedSettings::from(&Settings {
                    name: None,
                    profile: "work".into(),
                    effort: None,
                    environment: None,
                })),
                "settings",
            ),
            (Recorded::Started { at_ms: 0 }, "started"),
            (
                Recorded::Attempt(RecordedAttempt::from(&attempt())),
                "attempt",
            ),
            (Recorded::Child { name: "kid".into() }, "child"),
            (
                Recorded::Done(Done {
                    outcome: Some(Outcome::Completed),
                    error: None,
                    detail: None,
                    ms: 1,
                    at_ms: None,
                }),
                "done",
            ),
        ];
        assert_eq!(cases.len(), 8);
        for (recorded, tag) in cases {
            let value = serde_json::to_value(&recorded).unwrap();
            assert_eq!(value["type"], json!(tag));
            assert_eq!(serde_json::from_value::<Recorded>(value).unwrap(), recorded);
        }
    }
}

#[cfg(test)]
mod codec_tests {
    use super::*;
    use crate::conversation::{Call, CallKind, Function, Status, ToolResult};
    use crate::error::Error;
    use lh_testkit::{Pieces, Rng, fuzz};
    use std::io::BufReader;

    #[test]
    fn the_reserved_fields_are_those_the_harness_writes() {
        let chat = "messages stream_options max_tokens reasoning_effort";
        let responses = "instructions input store include parallel_tool_calls max_output_tokens reasoning prompt_cache_key";
        let anthropic = "system messages max_tokens output_config cache_control";
        for (wire, fields) in [
            (Wire::ChatCompletions, chat),
            (Wire::OpenaiResponses, responses),
            (Wire::AnthropicMessages, anthropic),
        ] {
            for field in fields.split(' ').chain(["model", "stream", "tools"]) {
                assert!(wire.reserved(field), "{field}");
            }
            for field in ["provider", "metadata", "temperature", ""] {
                assert!(!wire.reserved(field), "{field}");
            }
        }
        assert!(!Wire::ChatCompletions.reserved("input"));
        assert!(!Wire::OpenaiResponses.reserved("messages"));
        // A Claude profile turns thinking on itself.
        assert!(!Wire::AnthropicMessages.reserved("thinking"));
    }

    #[test]
    fn an_lh_written_wait_after_a_final_answer_goes_on_each_wire() {
        // A final answer while children run, then the wait lh writes: an
        // assistant message with a call and no content, and its result.
        let wait = Call {
            id: "lh-wait-1".into(),
            kind: CallKind::Function,
            function: Function {
                name: "agent".into(),
                arguments: r#"{"wait":["w"]}"#.into(),
            },
        };
        let messages = [
            Message::text(Role::System, "system".into()),
            Message::text(Role::User, "delegate".into()),
            Message::text(Role::Assistant, "final".into()),
            Message {
                content: None,
                tool_calls: vec![wait],
                ..Message::text(Role::Assistant, String::new())
            },
            Message {
                tool_call_id: Some("lh-wait-1".into()),
                ..Message::text(Role::Tool, "w (worker): done".into())
            },
        ];
        let body = |wire: Wire| {
            let request = wire.request(
                &Target {
                    endpoint: "http://127.0.0.1:1",
                    model: "m",
                    max_tokens: Some(64),
                    effort: None,
                    cache_key: "key",
                    cache_ttl: CacheTtl::OneHour,
                    reasoning: Reasoning::Text,
                },
                Vec::new(),
                &messages,
                &mut Urls::default(),
                lh_testkit::sha256,
            );
            request.unwrap().body
        };
        // Chat: the call alone, without content.
        let chat = &body(Wire::ChatCompletions)["messages"];
        assert_eq!(chat[2], json!({"role":"assistant","content":"final"}));
        assert_eq!(chat[3].get("content"), None);
        assert_eq!(chat[3]["tool_calls"][0]["id"], "lh-wait-1");
        assert_eq!(chat[4]["tool_call_id"], "lh-wait-1");
        // Responses: the call as its own item after the answer.
        let input = &body(Wire::OpenaiResponses)["input"];
        assert_eq!(input[1]["content"], "final");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "lh-wait-1");
        assert_eq!(input[3]["type"], "function_call_output");
        // Claude: two assistant turns in a row, which it reads as one; the
        // call's turn is never empty.
        let claude = &body(Wire::AnthropicMessages)["messages"];
        assert_eq!(
            claude[1]["content"],
            json!([{"type":"text","text":"final"}])
        );
        assert_eq!(claude[2]["role"], "assistant");
        assert_eq!(claude[2]["content"][0]["type"], "tool_use");
        assert_eq!(claude[2]["content"].as_array().unwrap().len(), 1);
        assert_eq!(claude[3]["content"][0]["tool_use_id"], "lh-wait-1");
    }

    #[test]
    fn provider_state_goes_back_only_to_where_it_came_from() {
        let mut reply = Message::text(Role::Assistant, "answer".into());
        reply.provider_state = Some(Replay {
            endpoint: "https://a".into(),
            model: "m".into(),
            ..Replay::new(
                Wire::OpenaiResponses,
                vec![
                    json!({"type":"reasoning","id":"r","summary":[],"encrypted_content":"x"}),
                    json!({"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"answer"}]}),
                ],
            )
        });
        let messages = [Message::text(Role::User, "hi".into()), reply];
        let request = |wire: Wire, endpoint: &str| {
            let (urls, ttl) = (&mut Urls::default(), CacheTtl::OneHour);
            (wire.request(
                &Target {
                    endpoint,
                    model: "m",
                    max_tokens: None,
                    effort: None,
                    cache_key: "",
                    cache_ttl: ttl,
                    reasoning: Reasoning::Text,
                },
                Vec::new(),
                &messages,
                urls,
                lh_testkit::sha256,
            ))
            .unwrap()
        };
        let sent = request(Wire::OpenaiResponses, "https://a");
        assert_eq!(sent.body["input"][1]["type"], "reasoning");
        assert_eq!(sent.unsent, 0);
        // Elsewhere the reply goes as its text, without its reasoning.
        let sent = request(Wire::OpenaiResponses, "https://b");
        assert_eq!(sent.body["input"][1]["content"], "answer");
        assert_eq!(sent.body["input"].as_array().unwrap().len(), 2);
        assert_eq!(sent.unsent, 1);
        let sent = request(Wire::ChatCompletions, "https://a");
        assert_eq!(sent.body["messages"][1]["content"], "answer");
        assert_eq!(sent.unsent, 1);
    }

    #[test]
    fn a_recorded_state_is_checked_by_the_wire_that_wrote_it() {
        let reply = |wire: Wire, output: Value| {
            let mut message = Message::text(Role::Assistant, "answer".into());
            message.provider_state = Some(Replay::new(wire, vec![output]));
            message
        };
        let chat = reply(
            Wire::ChatCompletions,
            json!({"type":"reasoning.text","text":"t","signature":"s"}),
        );
        let responses = reply(
            Wire::OpenaiResponses,
            json!({"type":"reasoning","id":"r","summary":[],"encrypted_content":"x"}),
        );
        // Each state is checked as its own wire's.
        assert!(super::check(&chat).is_ok());
        assert!(super::check(&responses).is_ok());
        // A state marked as Claude's is checked as Claude's, so a chat-shaped
        // one fails.
        let claude = reply(
            Wire::AnthropicMessages,
            json!({"type":"reasoning.text","text":"t","signature":"s"}),
        );
        assert!(super::check(&claude).is_err());
        // Reasoning without a state is text, which any wire may send.
        let mut thought = Message::text(Role::Assistant, "answer".into());
        thought.reasoning = Some("t".into());
        assert!(super::check(&thought).is_ok());
    }

    #[test]
    fn a_seal_stays_with_its_wire_and_model() {
        // A reply sealed by `wire` for model "m" on endpoint "https://a",
        // after the prefix a turn of `wire` would send.
        let sealed = |wire: Wire, output: Vec<Value>, reasoning: &str| {
            let user = Message::text(Role::User, "hi".into());
            let first = send_a(wire, std::slice::from_ref(&user));
            let mut reply = Message::text(Role::Assistant, "answer".into());
            reply.reasoning = Some(reasoning.into());
            reply.provider_state = Some(Replay::new(wire, output));
            record(&mut reply, &first);
            vec![user, reply]
        };
        let request = |wire: Wire, model: &str, messages: &[Message]| {
            let (urls, ttl) = (&mut Urls::default(), CacheTtl::OneHour);
            let request = wire.request(
                &Target {
                    endpoint: "https://a",
                    model,
                    max_tokens: Some(64),
                    effort: None,
                    cache_key: "",
                    cache_ttl: ttl,
                    reasoning: Reasoning::Text,
                },
                Vec::new(),
                messages,
                urls,
                lh_testkit::sha256,
            );
            request.unwrap()
        };
        let send =
            |wire: Wire, model: &str, messages: &[Message]| request(wire, model, messages).body;
        let unsent =
            |wire: Wire, model: &str, messages: &[Message]| request(wire, model, messages).unsent;
        // Chat's details go back only to the model that wrote them. Another
        // model on the same endpoint gets the reasoning text.
        let details = json!({"type":"reasoning.text","text":"t","signature":"s"});
        let chat = sealed(Wire::ChatCompletions, vec![details.clone()], "t");
        let body = send(Wire::ChatCompletions, "m", &chat);
        assert_eq!(body["messages"][1]["reasoning_details"], json!([details]));
        let body = send(Wire::ChatCompletions, "n", &chat);
        assert_eq!(body["messages"][1]["reasoning"], "t");
        assert_eq!(body["messages"][1].get("reasoning_details"), None);
        assert_eq!(unsent(Wire::ChatCompletions, "n", &chat), 0);
        // Details with no reasoning text do not go to another model, so the
        // reply counts as unsent there.
        let mut textless = chat.clone();
        textless[1].reasoning = None;
        assert_eq!(unsent(Wire::ChatCompletions, "n", &textless), 1);
        // Responses' seal goes to Responses only: Chat gets the reasoning
        // text, and Claude gets neither the seal nor the text.
        let responses = sealed(
            Wire::OpenaiResponses,
            vec![
                json!({"type":"reasoning","id":"r","summary":[{"type":"summary_text","text":"thinking"}],"encrypted_content":"opaque-synthetic-reasoning"}),
                json!({"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"answer"}]}),
            ],
            "thinking",
        );
        let body = send(Wire::ChatCompletions, "m", &responses);
        assert_eq!(body["messages"][1]["reasoning"], "thinking");
        assert!(!body.to_string().contains("opaque-synthetic-reasoning"));
        let body = send(Wire::AnthropicMessages, "m", &responses);
        assert!(!body.to_string().contains("opaque-synthetic-reasoning"));
        let body = send(Wire::OpenaiResponses, "m", &responses);
        assert!(body.to_string().contains("opaque-synthetic-reasoning"));
        // Claude's seal goes to Claude only: Responses gets neither the
        // signature nor the thinking block.
        let claude = sealed(
            Wire::AnthropicMessages,
            vec![
                json!({"type":"thinking","thinking":"thought-synthetic","signature":"sig-synthetic"}),
                json!({"type":"text","text":"answer"}),
            ],
            "thought-synthetic",
        );
        let body = send(Wire::OpenaiResponses, "m", &claude);
        assert!(!body.to_string().contains("sig-synthetic"));
        assert!(!body.to_string().contains("thought-synthetic"));
        assert_eq!(unsent(Wire::OpenaiResponses, "m", &claude), 1);
        let body = send(Wire::AnthropicMessages, "m", &claude);
        assert!(body.to_string().contains("sig-synthetic"));
    }

    /// Sends `messages` to endpoint `https://a` and model `m`, as a turn does.
    fn send_a(wire: Wire, messages: &[Message]) -> Request {
        let (urls, ttl) = (&mut Urls::default(), CacheTtl::OneHour);
        wire.request(
            &Target {
                endpoint: "https://a",
                model: "m",
                max_tokens: Some(64),
                effort: None,
                cache_key: "key",
                cache_ttl: ttl,
                reasoning: Reasoning::Text,
            },
            Vec::new(),
            messages,
            urls,
            lh_testkit::sha256,
        )
        .unwrap()
    }
    /// Records `message`'s state as sent to `https://a` and model `m`, with the
    /// prefix `first` was sent after.
    fn record(message: &mut Message, first: &Request) {
        let state = message.provider_state.as_mut().unwrap();
        (state.endpoint, state.model) = ("https://a".into(), "m".into());
        state.prefix.clone_from(&first.prefix);
    }
    /// A Claude reply whose thinking comes before its text and after it.
    fn interleaved() -> Message {
        let thought = |text: &str, signature: &str| json!({"type":"thinking","thinking":text,"signature":signature});
        let mut reply = Message::text(Role::Assistant, "answer".into());
        reply.reasoning = Some("A\n\nB".into());
        reply.provider_state = Some(Replay::new(
            Wire::AnthropicMessages,
            vec![
                thought("A", "sa"),
                json!({"type":"text","text":"answer"}),
                thought("B", "sb"),
            ],
        ));
        reply
    }
    #[test]
    fn interleaved_claude_thinking_goes_back_only_while_unedited() {
        let mut history = vec![
            Message::text(Role::System, "rules".into()),
            Message::text(Role::User, "go".into()),
        ];
        let first = send_a(Wire::AnthropicMessages, &history);
        let mut reply = interleaved();
        record(&mut reply, &first);
        let output = reply.provider_state.as_ref().unwrap().output.clone();
        let at = history.len();
        history.push(reply);
        history.push(Message::text(Role::User, "more".into()));
        // Unedited, the whole reply goes back, thinking on both sides of its text.
        let sent = send_a(Wire::AnthropicMessages, &history);
        assert_eq!(sent.body["messages"][1]["content"], json!(output));
        assert_eq!(sent.unsent, 0);
        // Edited, only its leading thinking is kept. Its reasoning still says
        // both, so that seal does not go: the text goes with no thinking.
        let edited = (history[at].provider_state.as_ref())
            .and_then(|state| Wire::AnthropicMessages.edited(state));
        history[at].content = Some("better".into());
        history[at].provider_state = edited;
        let sent = send_a(Wire::AnthropicMessages, &history);
        assert_eq!(
            sent.body["messages"][1]["content"],
            json!([{"type":"text","text":"better"}])
        );
        assert_eq!(sent.unsent, 1);
    }
    #[test]
    fn a_seal_that_no_longer_matches_its_reply_is_left_out() {
        let mut history = vec![
            Message::text(Role::System, "rules".into()),
            Message::text(Role::User, "go".into()),
        ];
        let first = send_a(Wire::AnthropicMessages, &history);
        let mut reply = Message {
            content: None,
            tool_calls: vec![Call::shell("c1".into(), r#"{"command":"ls"}"#.into())],
            reasoning: Some("A".into()),
            ..Message::text(Role::Assistant, String::new())
        };
        reply.provider_state = Some(Replay::new(
            Wire::AnthropicMessages,
            vec![
                json!({"type":"thinking","thinking":"A","signature":"sa"}),
                json!({"type":"tool_use","id":"c1","name":"shell","input":{"command":"ls"}}),
            ],
        ));
        record(&mut reply, &first);
        history.push(reply);
        history.push(Message::tool(
            "c1".into(),
            ToolResult::new(Status::Exited),
            "out".into(),
        ));
        // The text changed without an edit, so the seal no longer matches the
        // reply. The reply goes as its text and calls, with no thinking: no error.
        history[2].content = Some("changed".into());
        let sent = send_a(Wire::AnthropicMessages, &history);
        let content = &sent.body["messages"][1]["content"];
        assert_eq!(content[0], json!({"type":"text","text":"changed"}));
        assert_eq!(content[1]["type"], "tool_use");
        assert_eq!(content.as_array().unwrap().len(), 2);
        assert_eq!(sent.unsent, 1);
    }
    #[test]
    fn responses_reasoning_text_stands_for_reasoning_without_a_summary() {
        let reasoning = json!({"id":"rs","type":"reasoning","summary":[],
            "content":[{"type":"reasoning_text","text":"why not"}]});
        let answer = json!({"id":"msg","type":"message","role":"assistant",
            "content":[{"type":"output_text","text":"answer"}],"status":"completed"});
        let events = [
            json!({"type":"response.created","response":{"id":"resp"}}),
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"id":"rs","type":"reasoning","summary":[],"content":[]}}),
            json!({"type":"response.reasoning_text.delta","item_id":"rs",
                "output_index":0,"content_index":0,"delta":"why not"}),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
            json!({"type":"response.output_item.added","output_index":1,
                "item":{"id":"msg","type":"message","role":"assistant","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":"msg",
                "output_index":1,"content_index":0,"delta":"answer"}),
            json!({"type":"response.output_item.done","output_index":1,"item":answer}),
            json!({"type":"response.completed",
                "response":{"id":"resp","status":"completed","output":[reasoning,answer]}}),
        ];
        let stream: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        let mut message = decoded(Wire::OpenaiResponses, stream.as_bytes());
        assert_eq!(message.reasoning.as_deref(), Some("why not"));
        let mut history = vec![
            Message::text(Role::System, "rules".into()),
            Message::text(Role::User, "go".into()),
        ];
        let first = send_a(Wire::OpenaiResponses, &history);
        record(&mut message, &first);
        history.push(message);
        history.push(Message::text(Role::User, "more".into()));
        // Unchanged, the reasoning item goes back as it came.
        let sent = send_a(Wire::OpenaiResponses, &history);
        assert_eq!(sent.body["input"][1], reasoning);
        assert_eq!(sent.unsent, 0);
        // Chat takes no seal, so the reasoning goes as its text.
        let sent = send_a(Wire::ChatCompletions, &history);
        assert_eq!(sent.body["messages"][2]["reasoning"], "why not");
        assert_eq!(sent.body["messages"][2]["content"], "answer");
        assert_eq!(sent.unsent, 0);
    }

    /// What a random reply holds, streamed in pieces.
    struct Reply {
        text: Vec<String>,
        reasoning: Vec<String>,
        /// Reasoning the provider hid: no text, only its own copy of it.
        hidden: bool,
        /// Call ID and the pieces of its arguments.
        calls: Vec<(String, Vec<String>)>,
    }
    /// Text with the characters JSON and SSE treat apart.
    fn text(rng: &mut Rng) -> String {
        let parts = ["a", " ", "\n", "\r\n\r\n", "\"", "\\", "é", "🙂", "data: x"];
        (0..rng.range(1..=6)).map(|_| *rng.pick(&parts)).collect()
    }
    fn pieces(rng: &mut Rng, text: &str) -> Vec<String> {
        let mut pieces = vec![String::new()];
        for c in text.chars() {
            if rng.chance(30) {
                pieces.push(String::new());
            }
            pieces.last_mut().unwrap().push(c);
        }
        pieces.retain(|piece| !piece.is_empty());
        pieces
    }
    fn reply(rng: &mut Rng) -> Reply {
        let mut reply = Reply {
            text: Vec::new(),
            reasoning: Vec::new(),
            hidden: false,
            calls: Vec::new(),
        };
        if rng.chance(50) {
            let reasoning = text(rng);
            reply.reasoning = pieces(rng, &reasoning);
        }
        reply.hidden = reply.reasoning.is_empty() && rng.chance(50);
        for index in 0..rng.below(3) {
            let arguments = json!({"command": text(rng)}).to_string();
            reply
                .calls
                .push((format!("call_{index}"), pieces(rng, &arguments)));
        }
        if reply.calls.is_empty() || rng.chance(50) {
            let mut text = text(rng);
            // Blank text alone is an empty reply.
            if reply.calls.is_empty() && text.trim().is_empty() {
                text.push('a');
            }
            reply.text = pieces(rng, &text);
        }
        reply
    }
    /// `values` as SSE events, with random line ends and comments.
    fn sse(rng: &mut Rng, values: &[Value]) -> Vec<u8> {
        let mut stream = Vec::new();
        for value in values {
            let end = *rng.pick(&["\n", "\r\n"]);
            if rng.chance(10) {
                stream.extend(format!(": keep-alive{end}").as_bytes());
            }
            // Claude names each event after its type.
            if let Some(name) = value["type"].as_str().filter(|_| rng.chance(80)) {
                stream.extend(format!("event: {name}{end}").as_bytes());
            }
            let value = match value {
                Value::String(marker) => marker.clone(),
                value => value.to_string(),
            };
            stream.extend(format!("data: {value}{end}{end}").as_bytes());
        }
        stream
    }
    fn chat(rng: &mut Rng, reply: &Reply) -> Vec<u8> {
        let delta = |delta: Value| json!({"choices":[{"index":0,"delta":delta}]});
        let mut values: Vec<_> = (reply.reasoning.iter())
            .map(|piece| delta(json!({"reasoning_content": piece})))
            .collect();
        if reply.hidden {
            let details = json!([{"type":"reasoning.encrypted","data":"opaque"}]);
            values.push(delta(json!({"reasoning_details": details})));
        }
        values.extend(
            reply
                .text
                .iter()
                .map(|piece| delta(json!({"content": piece}))),
        );
        for (index, (id, arguments)) in reply.calls.iter().enumerate() {
            for (n, piece) in arguments.iter().enumerate() {
                let call = match n {
                    0 => {
                        json!({"index":index,"id":id,"type":"function","function":{"name":"shell","arguments":piece}})
                    }
                    _ => json!({"index":index,"function":{"arguments":piece}}),
                };
                values.push(delta(json!({"tool_calls":[call]})));
            }
        }
        let reason = if reply.calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        };
        values.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]}));
        if rng.chance(50) {
            values.push(json!({"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2}}));
        }
        values.push("[DONE]".into());
        sse(rng, &values)
    }
    fn responses(rng: &mut Rng, reply: &Reply) -> Vec<u8> {
        let mut values = vec![json!({"type":"response.created","response":{"id":"resp"}})];
        let mut items = Vec::new();
        let mut item = |values: &mut Vec<Value>, start: Value, deltas: Vec<Value>, done: Value| {
            let index = items.len();
            values.push(
                json!({"type":"response.output_item.added","output_index":index,"item":start}),
            );
            for mut delta in deltas {
                delta["output_index"] = index.into();
                values.push(delta);
            }
            values
                .push(json!({"type":"response.output_item.done","output_index":index,"item":done}));
            items.push(done);
        };
        if !reply.reasoning.is_empty() || reply.hidden {
            let deltas = (reply.reasoning.iter())
                .map(|piece| json!({"type":"response.reasoning_summary_text.delta","item_id":"rs","summary_index":0,"delta":piece}))
                .collect();
            let summary: Vec<_> = (!reply.reasoning.is_empty())
                .then(|| json!({"type":"summary_text","text":reply.reasoning.concat()}))
                .into_iter()
                .collect();
            item(
                &mut values,
                json!({"id":"rs","type":"reasoning","summary":[]}),
                deltas,
                json!({"id":"rs","type":"reasoning","summary":summary,"encrypted_content":"opaque"}),
            );
        }
        if !reply.text.is_empty() {
            let deltas = (reply.text.iter())
                .map(|piece| json!({"type":"response.output_text.delta","item_id":"msg","content_index":0,"delta":piece}))
                .collect();
            let content = [json!({"type":"output_text","text":reply.text.concat()})];
            item(
                &mut values,
                json!({"id":"msg","type":"message","role":"assistant","content":[],"status":"in_progress"}),
                deltas,
                json!({"id":"msg","type":"message","role":"assistant","content":content,"status":"completed"}),
            );
        }
        for (id, arguments) in &reply.calls {
            let item_id = format!("fc_{id}");
            let deltas = (arguments.iter())
                .map(|piece| json!({"type":"response.function_call_arguments.delta","item_id":item_id,"delta":piece}))
                .collect();
            let call = |arguments: String| json!({"id":item_id,"type":"function_call","call_id":id,"name":"shell","arguments":arguments,"status":"completed"});
            item(
                &mut values,
                call(String::new()),
                deltas,
                call(arguments.concat()),
            );
        }
        let mut response = json!({"id":"resp","status":"completed","output":items});
        if rng.chance(50) {
            response["usage"] = json!({"input_tokens":3,"output_tokens":2,"total_tokens":5});
        }
        values.push(json!({"type":"response.completed","response":response}));
        sse(rng, &values)
    }
    fn anthropic(rng: &mut Rng, reply: &Reply) -> Vec<u8> {
        let usage = json!({"input_tokens":3,"output_tokens":1});
        let mut values = vec![
            json!({"type":"message_start","message":{"id":"msg","type":"message",
            "role":"assistant","content":[],"stop_reason":null,"usage":usage}}),
        ];
        let mut index = 0;
        let mut block = |values: &mut Vec<Value>, start: Value, deltas: Vec<Value>| {
            values.push(json!({"type":"content_block_start","index":index,"content_block":start}));
            for delta in deltas {
                if rng.chance(10) {
                    values.push(json!({"type":"ping"}));
                }
                values.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
            }
            values.push(json!({"type":"content_block_stop","index":index}));
            index += 1;
        };
        if !reply.reasoning.is_empty() {
            let mut deltas: Vec<_> = (reply.reasoning.iter())
                .map(|piece| json!({"type":"thinking_delta","thinking":piece}))
                .collect();
            deltas.push(json!({"type":"signature_delta","signature":"c2ln"}));
            let start = json!({"type":"thinking","thinking":"","signature":""});
            block(&mut values, start, deltas);
        }
        if reply.hidden {
            let start = json!({"type":"redacted_thinking","data":"opaque"});
            block(&mut values, start, Vec::new());
        }
        if !reply.text.is_empty() {
            let deltas = (reply.text.iter())
                .map(|piece| json!({"type":"text_delta","text":piece}))
                .collect();
            block(&mut values, json!({"type":"text","text":""}), deltas);
        }
        for (id, arguments) in &reply.calls {
            let deltas = (arguments.iter())
                .map(|piece| json!({"type":"input_json_delta","partial_json":piece}))
                .collect();
            let start = json!({"type":"tool_use","id":id,"name":"shell","input":{}});
            block(&mut values, start, deltas);
        }
        let reason = match reply.calls.is_empty() {
            true => "end_turn",
            false => "tool_use",
        };
        values.push(
            json!({"type":"message_delta","delta":{"stop_reason":reason},
            "usage":{"output_tokens":2}}),
        );
        values.push(json!({"type":"message_stop"}));
        sse(rng, &values)
    }

    /// Decodes `stream` in random pieces, checking after every event that
    /// the text shown only grows: the screen prints it as it comes.
    fn read<D: Decode + Default>(rng: &mut Rng, stream: &[u8]) -> (D, Result<()>) {
        let width = *rng.pick(&[1, 5, 64, 8192]);
        let input = BufReader::with_capacity(width, Pieces::new(stream, rng));
        let mut decoder = D::default();
        let mut last = (String::new(), String::new(), (0, 0));
        let result = decode(&mut decoder, input, &mut |decoder: &D| {
            let (text, reasoning) = decoder.shown();
            let streamed = decoder.streamed();
            assert!(text.starts_with(&last.0) && reasoning.starts_with(&last.1));
            assert!(streamed.0 >= last.2.0 && streamed.1 >= last.2.1);
            last = (text.into(), reasoning.into(), streamed);
            Ok(())
        });
        (decoder, result)
    }
    fn check<D: Decode + Default>(rng: &mut Rng, reply: &Reply, stream: &[u8]) {
        let (decoder, result) = read::<D>(rng, stream);
        result.unwrap();
        let message = decoder.result().unwrap().message;
        assert_eq!(
            message.content.as_deref().unwrap_or(""),
            reply.text.concat()
        );
        let calls: Vec<_> = (message.tool_calls.iter())
            .map(|call| (call.id.clone(), call.function.arguments.clone()))
            .collect();
        let expected: Vec<_> = (reply.calls.iter())
            .map(|(id, arguments)| (id.clone(), arguments.concat()))
            .collect();
        assert_eq!(calls, expected);
        assert_eq!(decoder.shown().1, reply.reasoning.concat());
        let whole = format!("{:?}", decoder.result());
        // Cut short, the reply is whole or a failure, never another reply.
        let cut = rng.below(stream.len());
        let (decoder, result) = read::<D>(rng, &stream[..cut]);
        if result.is_ok()
            && let Ok(reply) = decoder.result()
        {
            assert_eq!(format!("{:?}", Ok::<_, Error>(reply)), whole);
        }
        // Damaged, it fails by name or decodes; it never panics.
        let damaged = rng.mutate(stream);
        let (decoder, result) = read::<D>(rng, &damaged);
        if result.is_ok() {
            let _ = decoder.result();
        }
    }

    /// `stream`'s reply, as the decoder of `wire` reads it.
    fn decoded(wire: Wire, stream: &[u8]) -> Message {
        fn read<D: Decode + Default>(stream: &[u8]) -> Message {
            let mut decoder = D::default();
            feed(&mut decoder, stream, 64).unwrap();
            decoder.result().unwrap().message
        }
        match wire {
            Wire::ChatCompletions => read::<chat::Decoder>(stream),
            Wire::OpenaiResponses => read::<responses::Decoder>(stream),
            Wire::AnthropicMessages => read::<anthropic::Decoder>(stream),
        }
    }
    #[test]
    fn a_reply_goes_back_as_it_came_while_its_reasoning_says_the_same() {
        fuzz!(300, |rng| {
            let reply = reply(rng);
            let reasoning = reply.reasoning.concat();
            for wire in [
                Wire::ChatCompletions,
                Wire::OpenaiResponses,
                Wire::AnthropicMessages,
            ] {
                let stream = match wire {
                    Wire::ChatCompletions => chat(rng, &reply),
                    Wire::OpenaiResponses => responses(rng, &reply),
                    Wire::AnthropicMessages => anthropic(rng, &reply),
                };
                let send = |model: &str, messages: &[Message]| {
                    let (urls, ttl) = (&mut Urls::default(), CacheTtl::OneHour);
                    let request = wire.request(
                        &Target {
                            endpoint: "https://a",
                            model,
                            max_tokens: Some(64),
                            effort: None,
                            cache_key: "key",
                            cache_ttl: ttl,
                            reasoning: Reasoning::Text,
                        },
                        Vec::new(),
                        messages,
                        urls,
                        lh_testkit::sha256,
                    );
                    request.unwrap()
                };
                let mut history = vec![
                    Message::text(Role::System, "rules".into()),
                    Message::text(Role::User, "go".into()),
                ];
                let first = send("m", &history);
                // Every wire stores the reasoning as text.
                let mut message = decoded(wire, &stream);
                let shown = (!reasoning.is_empty()).then_some(reasoning.as_str());
                assert_eq!(message.reasoning.as_deref(), shown, "{wire:?}");
                if let Some(state) = &mut message.provider_state {
                    (state.endpoint, state.model) = ("https://a".into(), "m".into());
                    state.prefix.clone_from(&first.prefix);
                }
                let at = history.len();
                history.push(message);
                for (id, _) in &reply.calls {
                    let result = ToolResult::new(Status::Exited);
                    history.push(Message::tool(id.clone(), result, "out".into()));
                }
                history.push(Message::text(Role::User, "more".into()));
                // The next request extends the last byte for byte, and
                // sends the reasoning back.
                let next = send("m", &history);
                let key = match wire {
                    Wire::OpenaiResponses => "input",
                    _ => "messages",
                };
                let (was, now) = (first.body[key].to_string(), next.body[key].to_string());
                assert!(now.starts_with(&was[..was.len() - 1]), "{wire:?}");
                let quoted = json!(reasoning).to_string();
                assert!(now.contains(&quoted[1..quoted.len() - 1]), "{wire:?}");
                assert_eq!(next.unsent, 0);
                // Hidden reasoning goes back as the provider's own copy.
                if reply.hidden {
                    let marker = match wire {
                        Wire::ChatCompletions => "reasoning.encrypted",
                        Wire::OpenaiResponses => "encrypted_content",
                        Wire::AnthropicMessages => "redacted_thinking",
                    };
                    assert!(now.contains(marker), "{wire:?}");
                }
                // Changed reasoning goes as chat's text, unless chat sends the
                // reply's details, which hold while their prefix does. Responses
                // and Claude take it only in their seal, which no longer says it.
                history[at].reasoning = Some("changed".into());
                let changed = send("m", &history);
                let sent = changed.body.to_string().contains("changed");
                let chat_text = wire == Wire::ChatCompletions && !reply.hidden;
                let unsent = (wire != Wire::ChatCompletions) as usize;
                assert_eq!((sent, changed.unsent), (chat_text, unsent), "{wire:?}");
                // Changed back, the seal goes again.
                history[at].reasoning = shown.map(Into::into);
                assert_eq!(send("m", &history).body, next.body);
                // Responses and chat's details go back only to the model that
                // wrote them. Chat sends its text otherwise, so only a reply
                // with details and no text is left out.
                let other = send("other", &history);
                let sealed = match wire {
                    Wire::OpenaiResponses => !reasoning.is_empty() || reply.hidden,
                    Wire::ChatCompletions => {
                        history[at].provider_state.is_some() && reasoning.is_empty()
                    }
                    Wire::AnthropicMessages => false,
                };
                assert_eq!(other.unsent, sealed as usize, "{wire:?}");
            }
        });
    }
    #[test]
    fn tool_history_with_viewed_media_projects_across_all_wires() {
        fuzz!(50, |rng| {
            let mut reply = reply(rng);
            if reply.calls.is_empty() {
                reply
                    .calls
                    .push(("call_0".into(), vec![r#"{"command":"true"}"#.into()]));
            }
            let reasoning = reply.reasoning.concat();
            for origin in [
                Wire::ChatCompletions,
                Wire::OpenaiResponses,
                Wire::AnthropicMessages,
            ] {
                let stream = match origin {
                    Wire::ChatCompletions => chat(rng, &reply),
                    Wire::OpenaiResponses => responses(rng, &reply),
                    Wire::AnthropicMessages => anthropic(rng, &reply),
                };
                let mut history = vec![
                    Message::text(Role::System, "rules".into()),
                    Message::text(Role::User, "go".into()),
                ];
                let first = send_a(origin, &history);
                let mut message = decoded(origin, &stream);
                if message.provider_state.is_some() {
                    record(&mut message, &first);
                }
                history.push(message);
                for (index, (id, _)) in reply.calls.iter().enumerate() {
                    let mut result =
                        Message::tool(id.clone(), ToolResult::new(Status::Exited), "out".into());
                    if index == 0 {
                        result.files.push(crate::media::Media {
                            kind: crate::media::Kind::Png,
                            bytes: 3,
                            width: 1,
                            height: 1,
                            sha256: "b".repeat(64),
                            name: None,
                        });
                    }
                    history.push(result);
                }
                history.push(Message::text(Role::User, "more".into()));
                for target in [
                    Wire::ChatCompletions,
                    Wire::OpenaiResponses,
                    Wire::AnthropicMessages,
                ] {
                    let mut urls = Urls::default();
                    urls.insert("b".repeat(64), "data:image/png;base64,AAAA".into());
                    let sent = target
                        .request(
                            &Target {
                                endpoint: "https://a",
                                model: "m",
                                max_tokens: Some(64),
                                effort: None,
                                cache_key: "key",
                                cache_ttl: CacheTtl::OneHour,
                                reasoning: Reasoning::Text,
                            },
                            Vec::new(),
                            &history,
                            &mut urls,
                            lh_testkit::sha256,
                        )
                        .unwrap();
                    let body = &sent.body;
                    let (uses, results): (Vec<&str>, Vec<&str>) = match target {
                        Wire::ChatCompletions => {
                            let messages = body["messages"].as_array().unwrap();
                            (
                                messages
                                    .iter()
                                    .filter_map(|m| m["tool_calls"].as_array())
                                    .flatten()
                                    .map(|call| call["id"].as_str().unwrap())
                                    .collect(),
                                messages
                                    .iter()
                                    .filter_map(|m| m["tool_call_id"].as_str())
                                    .collect(),
                            )
                        }
                        Wire::OpenaiResponses => {
                            let input = body["input"].as_array().unwrap();
                            (
                                input
                                    .iter()
                                    .filter(|item| item["type"] == "function_call")
                                    .map(|item| item["call_id"].as_str().unwrap())
                                    .collect(),
                                input
                                    .iter()
                                    .filter(|item| item["type"] == "function_call_output")
                                    .map(|item| item["call_id"].as_str().unwrap())
                                    .collect(),
                            )
                        }
                        Wire::AnthropicMessages => {
                            let blocks: Vec<_> = body["messages"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .flat_map(|m| m["content"].as_array().unwrap())
                                .collect();
                            (
                                blocks
                                    .iter()
                                    .filter(|block| block["type"] == "tool_use")
                                    .map(|block| block["id"].as_str().unwrap())
                                    .collect(),
                                blocks
                                    .iter()
                                    .filter(|block| block["type"] == "tool_result")
                                    .map(|block| block["tool_use_id"].as_str().unwrap())
                                    .collect(),
                            )
                        }
                    };
                    assert_eq!(uses, results, "{origin:?} -> {target:?}");
                    assert_eq!(uses.len(), reply.calls.len());
                    match target {
                        Wire::ChatCompletions => {
                            let messages = body["messages"].as_array().unwrap();
                            let last_result =
                                messages.iter().rposition(|m| m["role"] == "tool").unwrap();
                            let viewed = &messages[last_result + 1];
                            assert_eq!(viewed["role"], "user");
                            let parts = viewed["content"].as_array().unwrap();
                            assert_eq!(parts.len(), 2);
                            assert_eq!(parts[0]["type"], "text");
                            assert!(parts[0]["text"].as_str().unwrap().contains(uses[0]));
                            assert_eq!(parts[1]["type"], "image_url");
                            assert_eq!(messages[last_result + 2]["content"], "more");
                        }
                        Wire::OpenaiResponses => {
                            let output = body["input"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .find(|item| item["type"] == "function_call_output")
                                .unwrap();
                            assert_eq!(output["call_id"], uses[0]);
                            let parts = output["output"].as_array().unwrap();
                            assert_eq!(parts.len(), 2);
                            assert_eq!(parts[0], json!({"type":"input_text","text":"out"}));
                            assert_eq!(parts[1]["type"], "input_image");
                        }
                        Wire::AnthropicMessages => {
                            let blocks = body["messages"]
                                .as_array()
                                .unwrap()
                                .iter()
                                .filter_map(|m| m["content"].as_array())
                                .find(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"))
                                .unwrap();
                            let count = uses.len();
                            assert_eq!(blocks.len(), count + 2);
                            assert!(blocks[..count].iter().all(|b| b["type"] == "tool_result"));
                            assert_eq!(blocks[count]["type"], "text");
                            assert!(blocks[count]["text"].as_str().unwrap().contains(uses[0]));
                            assert_eq!(blocks[count + 1]["type"], "image");
                        }
                    }
                    let encoded = body.to_string();
                    assert!(
                        encoded.contains("image/png") && encoded.contains("AAAA"),
                        "{origin:?} -> {target:?}"
                    );
                    let omitted = origin != target
                        && match target {
                            Wire::ChatCompletions => reply.hidden && reasoning.is_empty(),
                            _ => reply.hidden || !reasoning.is_empty(),
                        };
                    assert_eq!(
                        sent.unsent,
                        usize::from(omitted),
                        "{origin:?} -> {target:?}"
                    );
                }
            }
        });
    }

    #[test]
    fn random_chat_replies_decode_whole_from_any_pieces() {
        fuzz!(500, |rng| {
            let reply = reply(rng);
            let stream = chat(rng, &reply);
            check::<chat::Decoder>(rng, &reply, &stream);
        });
    }
    #[test]
    fn random_responses_replies_decode_whole_from_any_pieces() {
        fuzz!(500, |rng| {
            let reply = reply(rng);
            let stream = responses(rng, &reply);
            check::<responses::Decoder>(rng, &reply, &stream);
        });
    }
    #[test]
    fn random_anthropic_replies_decode_whole_from_any_pieces() {
        fuzz!(500, |rng| {
            let reply = reply(rng);
            let stream = anthropic(rng, &reply);
            check::<anthropic::Decoder>(rng, &reply, &stream);
        });
    }
}
