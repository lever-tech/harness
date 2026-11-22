//! Provider request codecs and reply stream decoders.
//! This crate frames SSE and checks provider replay state.
//! It takes portable model values and a digest supplied by the host.
#![deny(unreachable_pub, clippy::pub_use)]
pub mod event;
pub mod sse;

use lh_core::{
    base64, compaction, conversation, diagnostic, digest, error, json, media, model, record, text,
    time, url, usage,
};

pub mod anthropic;
pub mod chat;
pub mod responses;

pub mod request;
pub mod stream;

use crate::sse::Events;
use crate::{
    conversation::{Message, Replay, Role},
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
/// had no reasoning text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reasoning {
    #[default]
    Text,
    Content,
}
impl Reasoning {
    pub(crate) fn field(self) -> &'static str {
        match self {
            Self::Text => "reasoning",
            Self::Content => "reasoning_content",
        }
    }
}

/// Bytes of one reply's provider state.
const REPLAY_LIMIT: usize = 2 * 1024 * 1024;
/// Items of one reply's provider state.
const ITEM_LIMIT: usize = 64;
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
fn check(message: &Message) -> Result<()> {
    let Some(replay) = &message.provider_state else {
        return Ok(());
    };
    match replay.wire {
        Wire::OpenaiResponses => responses::validate_replay(message),
        Wire::ChatCompletions => chat::validate_replay(message),
        Wire::AnthropicMessages => anthropic::validate_replay(message),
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
    // Whether each message's seal goes, worked out once. One that does
    // not is left out: the reply goes as its text, reasoning, and calls.
    let seals: Vec<bool> = (messages.iter())
        .map(|m| seals(wire, endpoint, model, m))
        .collect();
    let unsent = (messages.iter().zip(&seals))
        .filter(|(m, sealed)| !**sealed && drops(wire, m))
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
/// Body fields the harness writes itself: those of a request with every
/// option set. `extra_body` may not replace them.
pub fn reserved(wire: Wire, key: &str) -> bool {
    let effort = Some(Effort::High);
    let system = Message::text(Role::System, "-".into());
    let to = Target {
        max_tokens: Some(1),
        effort,
        ..Target::default()
    };
    // Only the keys matter here, not what the prefix hashes to.
    let digest: Digest = |_| [0; 32];
    let body = request(
        wire,
        &to,
        vec![json!({})],
        &[system],
        &mut Urls::default(),
        digest,
    );
    body.is_ok_and(|request| request.body.get(key).is_some())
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
fn summary(replay: &Replay) -> Option<String> {
    match replay.wire {
        Wire::OpenaiResponses => responses::summary(replay),
        Wire::AnthropicMessages => anthropic::summary(replay),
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
    /// An observed semantic rejection, or a reply only after the end marker.
    /// The caller still validates transport framing before accepting a reply.
    fn result(&self) -> Result<ModelResult>;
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
    failure: Option<crate::diagnostic::Provider>,
}
/// Feeds `input`'s events to `decoder` up to its end marker, calling `each`
/// after every event.
pub(crate) fn decode<D: Decode, R: BufRead>(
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
        assert_eq!(Reasoning::Text.field(), "reasoning");
        assert_eq!(Reasoning::Content.field(), "reasoning_content");
    }
}

#[cfg(test)]
pub(crate) mod codec_tests {
    include!("codec_tests_0.rs");
    include!("codec_tests_1.rs");
}
