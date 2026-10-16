//! The provider protocols. A profile speaks one wire: it turns the
//! conversation into a request body, and the reply stream back into a message.
pub mod anthropic;
pub mod chat;
pub mod responses;

use crate::{
    conversation::{Message, Replay, Role},
    error::Result,
    media::Urls,
    sse::{Event, Events},
    usage::{Speed, Usage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::BufRead;

/// Bytes of one reply's provider state.
const REPLAY_LIMIT: usize = 2 * 1024 * 1024;
/// Items of one reply's provider state.
const ITEM_LIMIT: usize = 64;
/// Whether a reply's provider state is within both limits.
fn bounded(items: &[Value]) -> bool {
    items.len() <= ITEM_LIMIT && crate::json::encode(&items, REPLAY_LIMIT).is_ok()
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
/// A request body, without `extra_body`, and what its reply records of it.
#[derive(Debug)]
pub struct Request {
    pub body: Value,
    /// The `Prefix` hash of all it sends, where the wire checks thinking
    /// against one.
    pub prefix: Option<String>,
    /// Replies whose thinking it leaves out, as history before them changed.
    pub unsent: usize,
}
impl Wire {
    /// Checks a recorded message's provider state: Responses' output items,
    /// chat's `reasoning_details`, or Claude's content blocks.
    pub fn check(self, message: &Message) -> Result<()> {
        match self {
            Self::OpenaiResponses => responses::validate_replay(message),
            Self::ChatCompletions => chat::validate_replay(message),
            Self::AnthropicMessages => anthropic::validate_replay(message),
        }
    }
    /// The request body. `cache_key` routes every turn of a session to the
    /// same prompt cache, where the wire has one; `cache_ttl` is how long
    /// Claude keeps it.
    #[allow(clippy::too_many_arguments)]
    pub fn request(
        self,
        model: &str,
        tools: Vec<Value>,
        messages: &[Message],
        urls: &mut Urls,
        max_tokens: Option<u32>,
        effort: Option<Effort>,
        cache_key: &str,
        cache_ttl: CacheTtl,
    ) -> Result<Request> {
        Ok(match self {
            Self::ChatCompletions => {
                chat::request(model, tools, messages, urls, max_tokens, effort)?
            }
            Self::OpenaiResponses => {
                let mut body =
                    responses::request(model, tools, messages, urls, max_tokens, effort)?;
                body["prompt_cache_key"] = cache_key.into();
                Request {
                    body,
                    prefix: None,
                    unsent: responses::unsent(model, messages),
                }
            }
            Self::AnthropicMessages => {
                anthropic::request(model, tools, messages, urls, max_tokens, effort, cache_ttl)?
            }
        })
    }
    /// Body fields the harness writes itself: those of a request with every
    /// option set. `extra_body` may not replace them.
    pub fn reserved(self, key: &str) -> bool {
        let effort = Some(Effort::High);
        let system = Message::text(Role::System, "-".into());
        let body = self.request(
            "",
            vec![json!({})],
            &[system],
            &mut Urls::default(),
            Some(1),
            effort,
            "",
            CacheTtl::default(),
        );
        body.is_ok_and(|request| request.body.get(key).is_some())
    }
    /// The state an edited reply keeps: its reasoning, which cannot be
    /// changed, where the wire keeps reasoning in its state.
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
    responses::summary(replay).or_else(|| anthropic::summary(replay))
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
    use crate::conversation::{Call, CallKind, Function};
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
                "m",
                Vec::new(),
                &messages,
                &mut Urls::default(),
                Some(64),
                None,
                "key",
                CacheTtl::OneHour,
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

    /// What a random reply holds, streamed in pieces.
    struct Reply {
        text: Vec<String>,
        reasoning: Vec<String>,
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
            calls: Vec::new(),
        };
        if rng.chance(50) {
            let reasoning = text(rng);
            reply.reasoning = pieces(rng, &reasoning);
        }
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
        if !reply.reasoning.is_empty() {
            let deltas = (reply.reasoning.iter())
                .map(|piece| json!({"type":"response.reasoning_summary_text.delta","item_id":"rs","summary_index":0,"delta":piece}))
                .collect();
            let summary = [json!({"type":"summary_text","text":reply.reasoning.concat()})];
            item(
                &mut values,
                json!({"id":"rs","type":"reasoning","summary":[]}),
                deltas,
                json!({"id":"rs","type":"reasoning","summary":summary}),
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
