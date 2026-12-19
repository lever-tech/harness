//! Provider request codecs and reply stream decoders.
//! This crate frames SSE and checks provider replay state.
//! It takes portable model values and a digest supplied by the host.
#![deny(unreachable_pub, clippy::pub_use)]
pub mod event;
pub mod sse;

use lh_core::{
    base64, compaction, conversation, diagnostic, digest, error, json, media, model, record, text,
    time, usage,
};

pub mod anthropic;
pub mod chat;
pub mod gemini;
pub mod responses;

pub mod request;
pub mod stream;

use crate::sse::Events;
use crate::{
    conversation::{Assistant, Message, ReasoningField, Replay, Role},
    digest::{Digest, hex},
    error::{Error, Result},
    media::Urls,
    model::{CacheTtl, Effort, ModelResult, Replaced, Wire},
    sse::Event,
    usage::Usage,
};
use serde_json::{Value, json};
use std::{borrow::Cow, io::BufRead};

/// Bytes one model request body may take.
pub const BODY_LIMIT: usize = 512 * 1024 * 1024;

/// A Claude content block that is thinking, whole or redacted.
pub(crate) fn thinking(block: &Value) -> bool {
    matches!(
        block["type"].as_str(),
        Some("thinking" | "redacted_thinking")
    )
}

/// The name a backend reads a replayed reply's reasoning under. On the chat
/// wire, most take `reasoning`; a gateway whose thinking mode checks every
/// assistant message takes `reasoning_content`, present even when the reply
/// had no reasoning text. Google's takes none back: it asks for thinking in
/// `thinking_config` and streams its summaries as `<thought>` text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reasoning {
    #[default]
    Text,
    Content,
    Gemini,
}
impl Reasoning {
    /// `None` where the backend takes no reasoning text back.
    pub(crate) fn field(self) -> Option<&'static str> {
        match self {
            Self::Text => Some("reasoning"),
            Self::Content => Some("reasoning_content"),
            Self::Gemini => None,
        }
    }
}

/// Bytes of one reply's provider state.
const REPLAY_LIMIT: usize = 2 * 1024 * 1024;
/// Items of one reply's provider state.
const ITEM_LIMIT: usize = 64;
/// Error name for a provider content refusal across wires.
pub(crate) const PROVIDER_REFUSAL: &str = "ProviderRefusal";
/// Bytes kept from a provider's stop or incomplete reason in an error detail.
const REASON_LIMIT: usize = 128;
/// Bytes kept for one streamed tool call name, matching `Call::validate`.
const CALL_NAME_LIMIT: usize = 128;

/// Builds an `IncompleteResponse` error carrying a bounded semantic `reason`
/// detail when the provider supplied one.
pub(crate) fn incomplete(reason: Option<&str>) -> Error {
    let error = Error::new(Error::INCOMPLETE_RESPONSE);
    match reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        Some(reason) => error.with(error::Fact::Detail(
            "reason",
            text::prefix(reason, REASON_LIMIT).into(),
        )),
        None => error,
    }
}
/// The bytes the items of a reply's state take, each encoded alone: the one
/// measure a streamed item adds to and the provider's final array is held to,
/// so what a decoder accepts a frame at a time it also accepts whole. `None`
/// past `ITEM_LIMIT` items or `REPLAY_LIMIT` bytes.
fn state_bytes(items: &[Value]) -> Option<usize> {
    if items.len() > ITEM_LIMIT {
        return None;
    }
    let mut bytes = 0;
    for item in items {
        bytes += crate::json::encode(item, REPLAY_LIMIT).ok()?.len();
        if bytes > REPLAY_LIMIT {
            return None;
        }
    }
    Some(bytes)
}
fn bounded(items: &[Value]) -> bool {
    state_bytes(items).is_some()
}
fn append(out: &mut String, text: &str, limit: usize) -> Result<()> {
    if text.len() > limit.saturating_sub(out.len()) {
        return Err(Error::new("ResponseLimit"));
    }
    out.push_str(text);
    Ok(())
}

/// Parses an SSE event whose JSON payload names its own `type`, verifies
/// that any explicit SSE `event:` header matches that `type`, and passes the
/// parsed value and borrowed `type` name to `handle`.
pub(crate) fn typed_event<T>(
    event: &Event,
    handle: impl FnOnce(&Value, &str) -> Result<T>,
) -> Result<T> {
    let value = crate::json::value(&event.data)?;
    let name = crate::json::text(&value, "type")?;
    if !matches!(event.name.as_str(), "" | "message") && event.name != name {
        return Err(Error::new("InvalidStream"));
    }
    handle(&value, name)
}

/// Rejects a completed reply that carries neither non-whitespace text nor any
/// tool call, naming what it did have: `ReasoningOnly` where the model
/// reasoned, so the next request can go on from it.
pub(crate) fn ensure_non_empty(message: &Assistant) -> Result<()> {
    let blank = message
        .content
        .as_deref()
        .is_none_or(|text| text.trim().is_empty());
    if !blank || !message.tool_calls.is_empty() {
        return Ok(());
    }

    Err(empty_reply(message))
}
/// The error a reply that answers nothing gives: one that reasoned can be
/// gone on from, and one that did not has nothing to keep.
pub(crate) fn empty_reply(message: &Assistant) -> Error {
    let reasoned = message
        .reasoning
        .as_deref()
        .is_some_and(|text| !text.is_empty());

    match reasoned {
        true => Error::new(Error::REASONING_ONLY),
        false => Error::new(Error::EMPTY_RESPONSE),
    }
}

/// Renders an optional leading text part followed by each file attachment
/// (preceded by an optional label prefix) using the wire's text type and
/// file-part encoder.
pub(crate) fn media_parts<'a>(
    text_type: &str,
    text: Option<&str>,
    files: impl IntoIterator<Item = (Option<String>, &'a media::Media)>,
    urls: &mut Urls,
    render: impl Fn(&media::Media, &str) -> Value,
) -> Vec<Value> {
    let part = |text: &str| json!({"type": text_type, "text": text});
    let mut parts: Vec<Value> = text.map(part).into_iter().collect();
    for (prefix, file) in files {
        if let Some(prefix) = prefix {
            parts.push(part(&(prefix + &file.label())));
        }
        let url = urls.url(file.id());
        parts.push(render(file, &url));
    }
    parts
}

/// Accumulates files (and optional result blocks) across consecutive
/// `Role::Tool` messages, flushing them into one trailing user message when the
/// batch ends.
#[derive(Default)]
pub(crate) struct ToolBatch<'a> {
    blocks: Vec<Value>,
    files: Vec<(String, &'a media::Media)>,
}

impl<'a> ToolBatch<'a> {
    pub(crate) fn push_block(&mut self, block: Value) {
        self.blocks.push(block);
    }

    pub(crate) fn push_files(&mut self, id: &str, files: &'a [media::Media]) {
        self.files
            .extend(files.iter().map(|file| (format!("call {id}: "), file)));
    }

    /// Flushes into `prefix` and `wired` when `messages[index]` ends a
    /// `Role::Tool` run and there is anything to emit.
    pub(crate) fn flush_if_end(
        &mut self,
        messages: &[Message],
        index: usize,
        prefix: &mut Prefix,
        wired: &mut Vec<Value>,
        render: impl FnOnce(std::vec::Drain<'_, (String, &'a media::Media)>) -> Vec<Value>,
    ) {
        let end = messages[index].role() == Role::Tool
            && messages
                .get(index + 1)
                .is_none_or(|m| m.role() != Role::Tool);
        if !end || (self.blocks.is_empty() && self.files.is_empty()) {
            return;
        }
        let mut content = std::mem::take(&mut self.blocks);
        content.extend(render(self.files.drain(..)));
        let value = json!({"role": "user", "content": content});
        prefix.add(&value);
        wired.push(value);
    }
}
fn index(value: &Value, key: &str) -> Result<usize> {
    crate::json::field(value, key)?
        .as_u64()
        .filter(|&i| i < ITEM_LIMIT as u64)
        .map(|i| i as usize)
        .ok_or(Error::new("InvalidResponseIndex"))
}
fn sealed(mut message: Assistant, replay: Replay) -> Result<Assistant> {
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
    message: &Assistant,
    edit: impl Fn(&[Value]) -> Option<bool>,
    assemble: impl Fn(&[Value]) -> Result<Assistant>,
) -> Result<()> {
    let Some(replay) = &message.provider_state else {
        return Ok(());
    };
    let incompatible = || Error::new("IncompatibleContinuation");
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
pub(crate) struct Prefix {
    digest: Digest,
    chain: [u8; 32],
}
impl Prefix {
    pub(crate) fn new(tools: &Value, digest: Digest) -> Self {
        let chain = digest(&serde_json::to_vec(tools).expect("a JSON value encodes"));
        Self { digest, chain }
    }
    pub(crate) fn add(&mut self, value: &Value) {
        let mut bytes = self.chain.to_vec();
        serde_json::to_writer(&mut bytes, value).expect("a JSON value encodes");
        self.chain = (self.digest)(&bytes);
    }
    pub(crate) fn hash(&self) -> String {
        hex(&self.chain)
    }
    /// Whether `replay` came right after this prefix.
    pub(crate) fn holds(&self, replay: &Replay) -> bool {
        replay.prefix.as_deref() == Some(self.hash().as_str())
    }
}

/// Where a request goes and what it carries besides the tools and the
/// conversation. `cache_key` routes every turn of a session to the same
/// prompt cache, where the wire has one; `cache_ttl` is how long Claude keeps
/// it; `reasoning` is how the backend asks for thinking and takes it back.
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
    /// text goes instead; on Gemini, which takes no text, any reply with it.
    pub unsent: usize,
}
/// Checks a recorded message's provider state, if it has one: Responses'
/// output items, chat's `reasoning_details`, or Claude's content blocks, by
/// the wire that wrote it.
fn check(message: &Assistant) -> Result<()> {
    let Some(replay) = &message.provider_state else {
        return Ok(());
    };
    match replay.wire {
        Wire::OpenaiResponses => responses::validate_replay(message),
        Wire::ChatCompletions => chat::validate_replay(message),
        Wire::AnthropicMessages => anthropic::validate_replay(message),
        Wire::GeminiInteractions => gemini::validate_replay(message),
    }
}
/// The request body to `to`. `digest` hashes the prefix and the call IDs
/// Claude cannot take as they are.
pub(crate) fn request(
    wire: Wire,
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
    // The replies whose seal does not go, worked out once. Such a seal is
    // left out: the reply goes as its text, reasoning, and calls.
    let unsealed: Vec<Option<&Assistant>> = (messages.iter())
        .map(|message| match message {
            Message::Assistant(reply) if !seals(wire, endpoint, model, reply) => Some(reply),
            _ => None,
        })
        .collect();
    let unsent = (unsealed.iter().flatten())
        .filter(|reply| drops(wire, to.reasoning, reply))
        .count();
    let left = |reply: &&Assistant| reply.provider_state.is_some();
    let messages: Cow<[Message]> = match unsealed.iter().flatten().any(left) {
        false => Cow::Borrowed(messages),
        true => (messages.iter().zip(&unsealed))
            .map(|(message, unsealed)| match unsealed {
                Some(reply) => Message::Assistant(Assistant {
                    provider_state: None,
                    ..(*reply).clone()
                }),
                None => message.clone(),
            })
            .collect(),
    };
    let mut request = match wire {
        Wire::ChatCompletions => chat::request(to, tools, &messages, urls, digest)?,
        Wire::OpenaiResponses => {
            let mut body = responses::request(model, tools, &messages, urls, max_tokens, effort)?;
            body["prompt_cache_key"] = cache_key.into();
            Request {
                body,
                prefix: None,
                unsent: 0,
            }
        }
        Wire::AnthropicMessages => anthropic::request(to, tools, &messages, urls, digest)?,
        Wire::GeminiInteractions => gemini::request(to, tools, &messages, urls, digest)?,
    };
    request.unsent += unsent;

    // A request that offers no tool does not name the field: an empty list
    // is refused by some providers.
    if request.body["tools"].as_array().is_some_and(Vec::is_empty)
        && let Some(body) = request.body.as_object_mut()
    {
        body.remove("tools");
        body.remove("parallel_tool_calls");
    }

    Ok(request)
}
const CHAT_RESERVED: &[&str] = &[
    "extra_body",
    "max_tokens",
    "messages",
    "model",
    "reasoning_effort",
    "stream",
    "stream_options",
    "tools",
];
const RESPONSES_RESERVED: &[&str] = &[
    "include",
    "input",
    "instructions",
    "max_output_tokens",
    "model",
    "parallel_tool_calls",
    "prompt_cache_key",
    "reasoning",
    "store",
    "stream",
    "tools",
];
const ANTHROPIC_RESERVED: &[&str] = &[
    "cache_control",
    "max_tokens",
    "messages",
    "model",
    "output_config",
    "stream",
    "system",
    "tools",
];
const GEMINI_RESERVED: &[&str] = &[
    "generation_config",
    "input",
    "model",
    "store",
    "stream",
    "system_instruction",
    "tools",
];

pub fn reserved_keys(wire: Wire) -> &'static [&'static str] {
    match wire {
        Wire::ChatCompletions => CHAT_RESERVED,
        Wire::OpenaiResponses => RESPONSES_RESERVED,
        Wire::AnthropicMessages => ANTHROPIC_RESERVED,
        Wire::GeminiInteractions => GEMINI_RESERVED,
    }
}

/// Body fields the harness writes itself: those of a request with every
/// option set. `extra_body` may not replace them.
pub fn reserved(wire: Wire, key: &str) -> bool {
    reserved_keys(wire).contains(&key)
}

/// Whether `message`'s seal, the provider's own copy, goes in a request to
/// `endpoint` and `model`: only to the endpoint and wire that wrote it, on
/// Claude only to the same model, while the reasoning still says what the seal
/// does, and while the seal matches the reply's text and calls (`check`).
/// Claude's API keeps what another model can read. Each wire checks whether the
/// prefix holds as it builds the request.
fn seals(wire: Wire, endpoint: &str, model: &str, message: &Assistant) -> bool {
    let Some(replay) = &message.provider_state else {
        return false;
    };
    // Chat's details do not say their text; an edit clears them (`edited` gives none).
    let said = (replay.wire == Wire::ChatCompletions)
        || summary(replay).unwrap_or_default() == message.reasoning.as_deref().unwrap_or("");
    replay.endpoint == endpoint
        && replay.wire == wire
        && (matches!(wire, Wire::AnthropicMessages | Wire::GeminiInteractions)
            || replay.model == model)
        && said
        && check(message).is_ok()
}
/// Whether `message` loses reasoning when its seal does not go: Responses
/// and Claude send reasoning only in their own seal, so every other reply
/// with reasoning counts. Chat sends reasoning as text, so only a sealed
/// reply with no reasoning text counts, except to Gemini, which takes none.
fn drops(wire: Wire, reasoning: Reasoning, message: &Assistant) -> bool {
    let sealed = (message.provider_state.as_ref())
        .is_some_and(|r| r.wire == Wire::ChatCompletions || summary(r).is_some());
    match wire {
        Wire::ChatCompletions if reasoning != Reasoning::Gemini => {
            sealed && message.reasoning.is_none()
        }
        _ => sealed || message.reasoning.is_some(),
    }
}
/// The readable reasoning a reply's state holds: `None` without any, empty
/// when the provider hid all of it.
fn summary(replay: &Replay) -> Option<String> {
    match replay.wire {
        Wire::OpenaiResponses => responses::summary(replay),
        Wire::AnthropicMessages => anthropic::summary(replay),
        Wire::GeminiInteractions => gemini::summary(replay),
        Wire::ChatCompletions => None,
    }
}

/// What a model stream means, one event at a time.
pub trait Decode {
    /// Bytes in the largest event.
    const LIMIT: usize;
    /// Takes one event. True at the stream's actual end marker. A supported
    /// semantic finish failure defers to `result`, never returned before
    /// terminal accounting and trailing framing validate. Malformed protocol
    /// data still fails immediately.
    fn event(&mut self, event: Event) -> Result<bool>;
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
    /// What shows the provider at work: the bytes streamed, the calls named,
    /// the prompt tokens it reports read, and any bounded protocol step the
    /// wire records without visible text (closing a thought block, opening or
    /// closing a content block/step, retaining a signature or encrypted item,
    /// or observing a finish/stop reason). Any change is progress; a
    /// keepalive, or an event that changes none of them, is not.
    fn progress(&self) -> ((usize, usize), usize, Option<u64>, [usize; 4]) {
        let out = self.out();
        (self.streamed(), out.calls.len(), out.read, self.state())
    }
    /// Bounded protocol state beyond visible text, calls, and prompt reads,
    /// derived from the decoder's own state. Openers (`message_start`,
    /// `response.created`, `interaction.created`), keepalives, and empty
    /// deltas must leave this unchanged.
    fn state(&self) -> [usize; 4] {
        [0; 4]
    }
    /// An observed semantic rejection, or a reply only after the end marker.
    /// The caller still validates transport framing before accepting a reply.
    fn result(&self) -> Result<ModelResult>;
    /// The field a server streamed this reply's reasoning text in, where the
    /// wire keeps that name: what a reply that stopped short must go back
    /// under for the server to read it again.
    fn reasoning_field(&self) -> Option<ReasoningField> {
        None
    }
    /// The `message` of an error the provider streamed, if it gave one.
    fn provider(&self) -> Option<&crate::diagnostic::Provider> {
        self.out().failure.as_ref()
    }
}
#[derive(Default)]
pub struct Streamed {
    content: String,
    reasoning: String,
    arguments: usize,
    /// Tool call names decoded so far, in stream order, bounded by
    /// `conversation::CALL_LIMIT`.
    pub calls: Vec<String>,
    /// Prompt tokens a server reports it has read, where it reports its
    /// reading before the first token.
    read: Option<u64>,
    failure: Option<crate::diagnostic::Provider>,
}

impl Streamed {
    /// Records a decoded tool call name in stream order, bounded in count and
    /// length.
    pub(crate) fn push_call(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() || self.calls.len() >= conversation::CALL_LIMIT {
            return;
        }
        self.calls.push(text::prefix(name, CALL_NAME_LIMIT).into());
    }
}
/// Feeds `input`'s events to `decoder` up to its end marker, calling `each`
/// after every event.
#[cfg(test)]
pub(crate) fn decode<D: Decode, R: BufRead>(
    decoder: &mut D,
    input: R,
    each: &mut dyn FnMut(&D, &mut R) -> Result<()>,
) -> Result<()> {
    decode_with(decoder, input, &mut |_, _| {}, each)
}

/// Like `decode`, reporting to `framing` before each buffered read whether the
/// framer is finishing an arriving event (or draining trailing whitespace after
/// the end marker) rather than waiting between events.
pub(crate) fn decode_with<D: Decode, R: BufRead>(
    decoder: &mut D,
    input: R,
    framing: &mut dyn FnMut(&mut R, bool),
    each: &mut dyn FnMut(&D, &mut R) -> Result<()>,
) -> Result<()> {
    let mut events = Events::new(input, D::LIMIT);
    while let Some(event) = events.event_with(framing)? {
        let done = decoder.event(event)?;
        each(decoder, events.input_mut())?;
        if done {
            return events.finish_with(framing);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn feed<D: Decode>(decoder: &mut D, input: &[u8], width: usize) -> Result<()> {
    let input = std::io::BufReader::with_capacity(width, input);
    decode(decoder, input, &mut |_, _| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replys_reasoning_goes_in_the_field_its_backend_reads() {
        assert_eq!(Reasoning::default(), Reasoning::Text);
        assert_eq!(Reasoning::Text.field(), Some("reasoning"));
        assert_eq!(Reasoning::Content.field(), Some("reasoning_content"));
        assert_eq!(Reasoning::Gemini.field(), None);
        for (endpoint, reasoning) in [
            (
                "https://generativelanguage.googleapis.com/v1beta/openai",
                Reasoning::Gemini,
            ),
            (
                "https://opencode.ai/zen/v1/chat/completions",
                Reasoning::Content,
            ),
            (
                "https://openrouter.ai/api/v1/chat/completions",
                Reasoning::Text,
            ),
        ] {
            let dialect = model::Dialect::detect(Wire::ChatCompletions, endpoint);
            assert_eq!(request::reasoning(dialect), reasoning);
        }
        assert_eq!(request::reasoning(model::Dialect::ChatGpt), Reasoning::Text);
    }

    #[test]
    fn reserved_lists_match_full_request_top_level_keys_for_every_wire() {
        let system = Message::system("-".into());
        let digest: Digest = |_| [0; 32];

        for wire in Wire::ALL {
            let mut actual = std::collections::BTreeSet::new();
            for reasoning in [Reasoning::Text, Reasoning::Content, Reasoning::Gemini] {
                let to = Target {
                    max_tokens: Some(1),
                    effort: Some(Effort::High),
                    reasoning,
                    ..Target::default()
                };
                let built = request(
                    wire,
                    &to,
                    vec![json!({})],
                    std::slice::from_ref(&system),
                    &mut Urls::default(),
                    digest,
                )
                .unwrap();
                actual.extend(built.body.as_object().unwrap().keys().cloned());
            }
            let actual: Vec<&str> = actual.iter().map(String::as_str).collect();

            assert_eq!(actual, reserved_keys(wire), "wire {wire:?}");
            for key in &actual {
                assert!(
                    reserved(wire, key),
                    "missing reserved key {key} on {wire:?}"
                );
            }
            assert!(!reserved(wire, "temperature"));
            assert!(!reserved(wire, "unknown_extra_field"));
        }
    }

    #[test]
    fn streamed_calls_ignore_empty_names_and_bound_count_and_length() {
        let mut streamed = Streamed::default();
        streamed.push_call("");
        assert!(streamed.calls.is_empty());

        let long = "a".repeat(CALL_NAME_LIMIT + 32);
        streamed.push_call(&long);
        assert_eq!(streamed.calls.len(), 1);
        assert_eq!(streamed.calls[0].len(), CALL_NAME_LIMIT);

        for i in 1..=conversation::CALL_LIMIT + 4 {
            streamed.push_call(&format!("tool_{i}"));
        }
        assert_eq!(streamed.calls.len(), conversation::CALL_LIMIT);
    }

    #[test]
    fn streamed_push_call_ignores_whitespace_only_names() {
        let mut streamed = Streamed::default();
        for _ in 0..conversation::CALL_LIMIT + 4 {
            streamed.push_call("   \t\n ");
        }
        streamed.push_call("  shell  ");
        assert_eq!(streamed.calls, vec!["shell"]);
    }
}

#[cfg(test)]
pub(crate) mod codec_tests {
    include!("codec_tests_0.rs");
    include!("codec_tests_1.rs");
}

#[cfg(test)]
mod partial_tests {
    include!("partial_tests.rs");
}
