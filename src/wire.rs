//! The provider protocols. A profile speaks one wire: it turns the
//! conversation into a request body, and the reply stream back into a message.
pub mod chat;
pub mod responses;

use crate::{
    conversation::Message,
    error::{Error, Result},
    media::Urls,
    sse::{Event, Events},
    usage::{Speed, Usage},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::BufRead;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    #[default]
    ChatCompletions,
    OpenaiResponses,
}
impl Wire {
    /// Checks a recorded message's provider state. Only Responses keeps one.
    pub fn check(self, message: &Message) -> Result<()> {
        match self {
            Self::OpenaiResponses => responses::validate_replay(message),
            Self::ChatCompletions if message.provider_state.is_some() => {
                Err(Error::new("IncompatibleContinuation"))
            }
            Self::ChatCompletions => Ok(()),
        }
    }
    /// The request body, without `extra_body`. `cache_key` routes every
    /// turn of a session to the same prompt cache, where the wire has one.
    #[allow(clippy::too_many_arguments)]
    pub fn request(
        self,
        model: &str,
        tool: Value,
        messages: &[Message],
        urls: &mut Urls,
        max_tokens: Option<u32>,
        effort: Option<Effort>,
        cache_key: &str,
    ) -> Result<Value> {
        Ok(match self {
            Self::ChatCompletions => {
                chat::request(model, tool, messages, urls, max_tokens, effort)?
            }
            Self::OpenaiResponses => {
                let mut body = responses::request(model, tool, messages, urls, max_tokens, effort)?;
                body["prompt_cache_key"] = cache_key.into();
                body
            }
        })
    }
    /// Body fields the harness writes itself: those of a request with every
    /// option set. `extra_body` may not replace them.
    pub fn reserved(self, key: &str) -> bool {
        let effort = Some(Effort::High);
        let body = self.request(
            "",
            json!({}),
            &[],
            &mut Urls::default(),
            Some(1),
            effort,
            "",
        );
        body.is_ok_and(|body| body.get(key).is_some())
    }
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
    use crate::test_support::{Pieces, Rng, fuzz};
    use std::io::BufReader;

    #[test]
    fn the_reserved_fields_are_those_the_harness_writes() {
        let chat = "messages stream_options max_tokens reasoning_effort";
        let responses = "instructions input store include parallel_tool_calls max_output_tokens reasoning prompt_cache_key";
        for (wire, fields) in [
            (Wire::ChatCompletions, chat),
            (Wire::OpenaiResponses, responses),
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
            let text = text(rng);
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
}
