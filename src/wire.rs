//! The provider protocols. A profile speaks one wire: it turns the
//! conversation into a request body, and the reply stream back into a message.
pub mod anthropic;
pub mod chat;
pub mod responses;

use crate::{
    conversation::{Message, Replay, Role},
    error::{Error, Result},
    media::Urls,
    sse::{Event, Events},
    usage::{Speed, Usage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{borrow::Cow, io::BufRead};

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
#[derive(Clone)]
pub struct Prefix(ring::digest::Context);
impl Prefix {
    pub fn new(tools: &Value) -> Self {
        let mut prefix = Self(ring::digest::Context::new(&ring::digest::SHA256));
        prefix.add(tools);
        prefix
    }
    pub fn add(&mut self, value: &Value) {
        serde_json::to_writer(&mut *self, value).expect("a JSON value encodes");
    }
    /// Lowercase hex.
    pub fn hash(&self) -> String {
        let digest = self.0.clone().finish();
        digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }
    /// Whether `replay` came right after this prefix.
    pub fn holds(&self, replay: &Replay) -> bool {
        replay.prefix.as_deref() == Some(self.hash().as_str())
    }
}
impl std::io::Write for Prefix {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    #[default]
    ChatCompletions,
    OpenaiResponses,
    AnthropicMessages,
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
    fn field(self) -> &'static str {
        match self {
            Self::Text => "reasoning",
            Self::Content => "reasoning_content",
        }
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
    /// The request body to `to`.
    pub fn request(
        self,
        to: &Target,
        tools: Vec<Value>,
        messages: &[Message],
        urls: &mut Urls,
    ) -> Result<Request> {
        let &Target {
            endpoint,
            model,
            max_tokens,
            effort,
            cache_key,
            cache_ttl,
            reasoning,
        } = to;
        // Whether each message's seal goes, worked out once. One that does
        // not is left out: the reply goes as its text, reasoning, and calls.
        let seals: Vec<bool> = (messages.iter())
            .map(|m| self.seals(endpoint, model, m))
            .collect();
        let unsent = (messages.iter().zip(&seals))
            .filter(|(m, sealed)| !**sealed && self.drops(m))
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
            Self::ChatCompletions => {
                chat::request(model, tools, &messages, urls, max_tokens, effort, reasoning)?
            }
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
            Self::AnthropicMessages => {
                anthropic::request(model, tools, &messages, urls, max_tokens, effort, cache_ttl)?
            }
        };
        request.unsent += unsent;
        Ok(request)
    }
    /// Whether `message`'s seal, the provider's own copy, goes in a request
    /// to `endpoint` and `model`: only to the endpoint and wire that wrote it,
    /// except on Claude only to the same model, only while the reasoning still
    /// says what the seal does, and only while the seal still matches the
    /// reply's text and calls (`check`). Claude's API keeps what another model
    /// can read. Whether the prefix holds is checked as each wire builds the
    /// request.
    fn seals(self, endpoint: &str, model: &str, message: &Message) -> bool {
        let Some(replay) = &message.provider_state else {
            return false;
        };
        // Chat's details do not say their text; an edit clears them (`edited` gives none).
        let said = (replay.wire == Self::ChatCompletions)
            || summary(replay).unwrap_or_default() == message.reasoning.as_deref().unwrap_or("");
        replay.endpoint == endpoint
            && replay.wire == self
            && (self == Self::AnthropicMessages || replay.model == model)
            && said
            && check(message).is_ok()
    }
    /// How many replies' reasoning a request to `endpoint` and `model` leaves
    /// out. Responses and Claude send reasoning only in their own seal, so
    /// every other reply with reasoning counts. Chat sends reasoning as text,
    /// so only a sealed reply with no reasoning text counts.
    #[cfg(test)]
    fn unsent(self, endpoint: &str, model: &str, messages: &[Message]) -> usize {
        (messages.iter())
            .filter(|m| !self.seals(endpoint, model, m) && self.drops(m))
            .count()
    }
    /// Whether `message` loses reasoning when its seal does not go.
    fn drops(self, message: &Message) -> bool {
        let sealed = (message.provider_state.as_ref())
            .is_some_and(|r| r.wire == Self::ChatCompletions || summary(r).is_some());
        match self {
            Self::ChatCompletions => sealed && message.reasoning.is_none(),
            _ => sealed || message.reasoning.is_some(),
        }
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
        let body = self.request(&to, vec![json!({})], &[system], &mut Urls::default());
        body.is_ok_and(|request| request.body.get(key).is_some())
    }
    /// The seal an edited reply keeps: its reasoning items, which go back
    /// while the reasoning still says what they do. Chat keeps none.
    pub fn edited(self, replay: &Replay) -> Option<Replay> {
        match self {
            Self::ChatCompletions => None,
            Self::OpenaiResponses => responses::edited(replay),
            Self::AnthropicMessages => anthropic::edited(replay),
        }
    }
    /// Efforts the wire takes: Claude has no `none` or `minimal`.
    pub fn efforts(self) -> &'static [Effort] {
        match self {
            Self::AnthropicMessages => &Effort::ANTHROPIC,
            _ => &Effort::ALL,
        }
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

/// Decodes `input`, read `width` bytes at a time.
#[cfg(test)]
pub fn feed<D: Decode>(decoder: &mut D, input: &[u8], width: usize) -> Result<()> {
    let input = std::io::BufReader::with_capacity(width, input);
    decode(decoder, input, &mut |_| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{Call, CallKind, Function, Status, ToolResult};
    use crate::error::Error;
    use crate::test_support::{Pieces, Rng, fuzz};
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
        let send = |wire: Wire, model: &str, messages: &[Message]| {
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
            );
            request.unwrap().body
        };
        // Chat's details go back only to the model that wrote them. Another
        // model on the same endpoint gets the reasoning text.
        let details = json!({"type":"reasoning.text","text":"t","signature":"s"});
        let chat = sealed(Wire::ChatCompletions, vec![details.clone()], "t");
        let body = send(Wire::ChatCompletions, "m", &chat);
        assert_eq!(body["messages"][1]["reasoning_details"], json!([details]));
        let body = send(Wire::ChatCompletions, "n", &chat);
        assert_eq!(body["messages"][1]["reasoning"], "t");
        assert_eq!(body["messages"][1].get("reasoning_details"), None);
        assert_eq!(Wire::ChatCompletions.unsent("https://a", "n", &chat), 0);
        // Details with no reasoning text do not go to another model, so the
        // reply counts as unsent there.
        let mut textless = chat.clone();
        textless[1].reasoning = None;
        assert_eq!(Wire::ChatCompletions.unsent("https://a", "n", &textless), 1);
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
        assert_eq!(Wire::OpenaiResponses.unsent("https://a", "m", &claude), 1);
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
        fuzz(300, |rng| {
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
        fuzz(50, |rng| {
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
        fuzz(500, |rng| {
            let reply = reply(rng);
            let stream = chat(rng, &reply);
            check::<chat::Decoder>(rng, &reply, &stream);
        });
    }
    #[test]
    fn random_responses_replies_decode_whole_from_any_pieces() {
        fuzz(500, |rng| {
            let reply = reply(rng);
            let stream = responses(rng, &reply);
            check::<responses::Decoder>(rng, &reply, &stream);
        });
    }
    #[test]
    fn random_anthropic_replies_decode_whole_from_any_pieces() {
        fuzz(500, |rng| {
            let reply = reply(rng);
            let stream = anthropic(rng, &reply);
            check::<anthropic::Decoder>(rng, &reply, &stream);
        });
    }
}
