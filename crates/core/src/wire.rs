//! The provider protocols. A profile speaks one wire: it turns the
//! conversation into a request body, and the reply stream back into a message.
//! Here are the wire values (wire, the seal an edited reply keeps, the name a
//! backend reads a reply's reasoning back under, how long Claude keeps a cached
//! prefix, the reasoning effort), the request bodies, the stream decoding, and
//! the prefix hash, with its digest from the host.
//!
//! It also holds what a record and a live line look like on the wire
//! (`Recorded`, `redact`): a table of what a view is told, not the log with
//! some fields hidden. What stays behind is the provider's seal, reasoning
//! text, the frame's instructions and tools, the trace, a failure's own
//! detail and place, and the rule number that decided a call.
pub mod anthropic;
pub mod chat;
pub mod responses;

pub mod request;
pub mod stream;

use crate::sse::Events;
use crate::{
    conversation::{Call, Message, Prompt, Replay, Role, ToolResult},
    digest::{Digest, hex},
    error::{Error, Result},
    media::{Media, Urls},
    policy::{Action, Approval},
    record::{Attempt, McpRecord, Outcome, PolicyRecord, Record, Settings, Warm},
    sse::Event,
    usage::{Speed, Usage, UsageTotal},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::io::BufRead;

/// Bytes one request body may take: a model request, or a refresh of one.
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
/// is omitted, as an absent profile default does. `Disabled` is the wire's
/// explicit `none`; models with mandatory reasoning reject it.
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

include!("wire/recorded.rs");

/// Bytes of one reply's provider state.
const REPLAY_LIMIT: usize = 2 * 1024 * 1024;
/// Items of one reply's provider state.
const ITEM_LIMIT: usize = 64;
fn bounded(items: &[Value]) -> bool {
    items.len() <= ITEM_LIMIT && crate::json::encode(&items, REPLAY_LIMIT).is_ok()
}
fn append(out: &mut String, text: &str, limit: usize) -> Result<()> {
    if text.len() > limit.saturating_sub(out.len()) {
        return Err(Error::new("ResponseLimit"));
    }
    out.push_str(text);
    Ok(())
}
fn index(value: &Value, key: &str) -> Result<usize> {
    crate::json::field(value, key)?
        .as_u64()
        .filter(|&i| i < ITEM_LIMIT as u64)
        .map(|i| i as usize)
        .ok_or(Error::new("InvalidResponseIndex"))
}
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

/// Whether `message`'s seal, the provider's own copy, goes in a request to
/// `endpoint` and `model`: only to the endpoint and wire that wrote it, on
/// Claude only to the same model, while the reasoning still says what the seal
/// does, and while the seal matches the reply's text and calls (`check`).
/// Claude's API keeps what another model can read. Each wire checks whether the
/// prefix holds as it builds the request.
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
    /// Takes one event. True at the stream's actual end marker. A supported
    /// semantic finish failure defers to `result`, never returned before
    /// terminal accounting and trailing framing validate. Malformed protocol
    /// data still fails immediately.
    fn event(&mut self, event: Event) -> Result<bool>;
    /// Discard output and drain accounting to the protocol's terminal marker.
    /// Unlike `event`, this never assembles or repairs an assistant message.
    fn accounting(&mut self, event: Event) -> Result<bool>;
    /// Whether ordinary decoding saw its protocol's terminal marker. A
    /// caller must separately require successful trailing transport framing.
    fn terminal(&self) -> bool;
    /// An ordinary decoder's observed semantic rejection, independent of
    /// termination or framing. It stays final even if draining fails; it never
    /// establishes trustworthy usage or permits an assistant reply.
    fn rejection(&self) -> Option<Error>;
    /// Metering observed so far, independently of a usable assistant message.
    fn usage(&self) -> Result<Option<Usage>>;
    fn out(&self) -> &Streamed;
    /// The text and reasoning streamed so far.
    fn shown(&self) -> (&str, &str) {
        (&self.out().content, &self.out().reasoning)
    }
    /// Bytes streamed so far: of the answer (text and tool arguments), and of
    /// reasoning. They time the decode rate.
    fn streamed(&self) -> (usize, usize) {
        let out = self.out();
        (out.content.len() + out.arguments, out.reasoning.len())
    }
    /// An observed semantic rejection, or a reply only after the end marker.
    /// The caller still validates transport framing before accepting a reply.
    fn result(&self) -> Result<ModelResult>;
    /// The `message` of an error the provider streamed, if it gave one.
    fn provider(&self) -> Option<&crate::diagnostic::Provider> {
        self.out().failure.as_ref()
    }
    fn failure(&self) -> Option<&str> {
        self.out()
            .failure
            .as_ref()
            .and_then(|failure| failure.message.as_deref())
    }
}
#[derive(Default)]
pub struct Streamed {
    content: String,
    reasoning: String,
    arguments: usize,
    failure: Option<crate::diagnostic::Provider>,
}
/// Feeds `input`'s events to `decoder` up to its end marker, calling `each`
/// after every event.
pub fn decode<D: Decode, R: BufRead>(
    decoder: &mut D,
    input: R,
    each: &mut dyn FnMut(&D, &mut R) -> Result<()>,
) -> Result<()> {
    let mut events = Events::new(input, D::LIMIT);
    while let Some(event) = events.event()? {
        let done = decoder.event(event)?;
        each(decoder, events.input_mut())?;
        if done {
            return events.finish();
        }
    }
    Ok(())
}

/// Drains discarded output through terminal accounting, including the trailing
/// transport framing. EOF without a protocol terminator is never a refresh.
#[cfg(test)]
fn account<D: Decode>(decoder: &mut D, input: impl BufRead) -> Result<()> {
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

#[cfg(test)]
pub(crate) fn feed<D: Decode>(decoder: &mut D, input: &[u8], width: usize) -> Result<()> {
    let input = std::io::BufReader::with_capacity(width, input);
    decode(decoder, input, &mut |_, _| Ok(()))
}

#[cfg(test)]
mod tests {
    include!("wire/tests_0.rs");
}

/// The wire's promises, as tests: what crosses, what never does, and the tags a
/// second front end decodes.
#[cfg(test)]
mod recorded_tests {
    include!("wire/recorded_tests_0.rs");
}

#[cfg(test)]
pub(crate) mod codec_tests {
    include!("wire/codec_tests_0.rs");
    include!("wire/codec_tests_1.rs");
}

impl RecordedAttempt {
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
            crate::usage::Rate::measured(tokens.saturating_sub(1), last - first)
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
        // A cancel that carries usage reports what it spent; one without usage
        // is unknown, and a broken or refused response may have metered only
        // part of its output. Both mark the total incomplete.
        let last = total.last;
        let cancelled = self.error.as_deref() == Some(Error::CANCELLED);
        if self.error.is_some() && !(cancelled && self.usage.is_some()) {
            total.complete = false;
            total.unpriced = true;
        }
        if self.error.is_none() || self.usage.is_some() {
            total.add(self.usage, self.cost_usd_estimate);
            total.timed(self.speed());
        } else if self.output_ms.is_some() {
            total.add(None, None);
        }
        if self.summary {
            total.last = last;
        }
    }
}
