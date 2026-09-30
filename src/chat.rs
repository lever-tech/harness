use crate::{
    conversation::{self, Call, Message, ModelResult, Role, Usage},
    error::{Error, Result},
    json::{self, field},
    sse,
};
use serde_json::{Map, Value, json};

#[derive(Default)]
struct Partial {
    id: String,
    name: String,
    arguments: String,
}
pub struct Decoder {
    framing: sse::Decoder,
    content: String,
    reasoning: String,
    calls: Vec<Option<Partial>>,
    finish: Option<String>,
    done: bool,
    usage: Option<Usage>,
}
impl Default for Decoder {
    fn default() -> Self {
        Self {
            framing: sse::Decoder::new(256 * 1024),
            content: String::new(),
            reasoning: String::new(),
            calls: Vec::new(),
            finish: None,
            done: false,
            usage: None,
        }
    }
}
impl Decoder {
    pub fn content(&self) -> &str {
        &self.content
    }
    /// Provider reasoning trace. It is streamed to the caller, recorded with the
    /// assistant message, and replayed on later requests.
    pub fn reasoning(&self) -> &str {
        &self.reasoning
    }
    pub fn feed(&mut self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            if self.done {
                return if bytes.iter().all(u8::is_ascii_whitespace) {
                    Ok(())
                } else {
                    Err(Error::new("InvalidStream"))
                };
            }
            let (used, event) = self.framing.next(bytes)?;
            bytes = &bytes[used..];
            if let Some(event) = event {
                if !matches!(event.name.as_str(), "" | "message") {
                    return Err(Error::new("InvalidStream"));
                }
                self.event(&event.data)?;
            }
        }
        Ok(())
    }
    fn event(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes == b"[DONE]" {
            if self.finish.is_none() {
                // The server closed the stream without a terminal event. This
                // is a transient fault, unlike a finish reason the harness
                // refuses: a retry before any output is safe.
                return Err(Error::new("IncompleteStream"));
            }
            self.done = true;
            return Ok(());
        }
        let chunk = json::value(bytes)?;
        if chunk.get("error").is_some_and(|v| !v.is_null()) {
            return Err(Error::new("ProviderError"));
        }
        if let Some(usage) = chunk.get("usage").filter(|v| !v.is_null()) {
            if self.usage.is_some() {
                return Err(Error::new("InvalidStream"));
            }
            let mut parsed: Usage = serde_json::from_value(usage.clone())?;
            // OpenAI-compatible wires report cache counts as a breakdown of
            // prompt_tokens rather than top-level fields.
            parsed.cached_tokens = usage
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64);
            parsed.cache_write_tokens = usage
                .pointer("/prompt_tokens_details/cache_write_tokens")
                .and_then(Value::as_u64);
            self.usage = Some(parsed.sanitize());
        }
        let choices = field(&chunk, "choices")?
            .as_array()
            .ok_or(Error::new("InvalidStream"))?;
        if choices.is_empty() {
            return if chunk.get("usage").is_some_and(|v| v.is_object()) {
                Ok(())
            } else {
                Err(Error::new("InvalidStream"))
            };
        }
        if self.finish.is_some() {
            // OpenRouter ends a stream with a usage frame whose single choice
            // repeats the terminal finish_reason and carries no output, instead
            // of the empty choices array OpenAI uses. Accept only that shape as
            // accounting; anything else after the terminal event is invalid.
            if choices.len() == 1
                && accounting(&choices[0], self.finish.as_deref().unwrap_or_default())?
            {
                return Ok(());
            }
            return Err(Error::new("InvalidStream"));
        }
        if choices.len() != 1 || choices[0]["index"].as_u64() != Some(0) {
            return Err(Error::new("InvalidStream"));
        }
        let choice = &choices[0];
        let delta = field(choice, "delta")?;
        if !delta.is_object() {
            return Err(Error::new("InvalidStream"));
        }
        if optional(delta, "role")?.is_some_and(|v| v != "assistant") {
            return Err(Error::new("InvalidStream"));
        }
        // Reasoning traces are provider extensions the harness displays, records,
        // and replays on later requests. They are bounded like content and
        // tolerated, not rejected, so reasoning-capable providers work.
        for key in ["refusal", "function_call"] {
            if delta.get(key).is_some_and(|v| !v.is_null()) {
                return Err(Error::new("UnsupportedResponse"));
            }
        }
        append_reasoning(&mut self.reasoning, delta)?;
        if let Some(content) = optional(delta, "content")? {
            append(&mut self.content, content, conversation::TEXT_LIMIT)?;
        }
        if let Some(calls) = delta.get("tool_calls").filter(|v| !v.is_null()) {
            for value in calls.as_array().ok_or(Error::new("InvalidToolCall"))? {
                let index = field(value, "index")?
                    .as_u64()
                    .filter(|&n| n < 16)
                    .ok_or(Error::new("ToolLimit"))? as usize;
                self.calls
                    .resize_with(self.calls.len().max(index + 1), || None);
                let partial = self.calls[index].get_or_insert_with(Partial::default);
                if optional(value, "type")?.is_some_and(|v| v != "function") {
                    return Err(Error::new("UnsupportedTool"));
                }
                if let Some(id) = optional(value, "id")? {
                    append(&mut partial.id, id, 256)?;
                }
                if let Some(function) = value.get("function").filter(|v| !v.is_null()) {
                    if !function.is_object() {
                        return Err(Error::new("InvalidToolCall"));
                    }
                    if let Some(name) = optional(function, "name")? {
                        append(&mut partial.name, name, 128)?;
                    }
                    if let Some(args) = optional(function, "arguments")? {
                        append(&mut partial.arguments, args, conversation::ARGUMENT_LIMIT)?;
                    }
                }
            }
        }
        if let Some(reason) = optional(choice, "finish_reason")? {
            if !matches!(reason, "stop" | "tool_calls") {
                // A semantic finish (`length`, `content_filter`, ...) repeats
                // with the same request, so it is never retried.
                return Err(Error::new("IncompleteResponse"));
            }
            self.finish = Some(reason.into());
        }
        Ok(())
    }
    pub fn result(&self) -> Result<ModelResult> {
        if !self.done {
            // The transport ended without `[DONE]`; no terminal event was seen.
            return Err(Error::new("IncompleteStream"));
        }
        let mut message = Message::text(Role::Assistant, self.content.clone());
        message.reasoning = (!self.reasoning.is_empty()).then(|| self.reasoning.clone());
        for slot in &self.calls {
            let call = slot.as_ref().ok_or(Error::new("InvalidToolCall"))?;
            message.tool_calls.push(Call {
                id: call.id.clone(),
                kind: "function".into(),
                function: conversation::Function {
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                },
            });
        }
        if (self.finish.as_deref() == Some("tool_calls")) == message.tool_calls.is_empty() {
            return Err(Error::new("InvalidToolCall"));
        }
        conversation::validate_calls(&message.tool_calls)?;
        Ok(ModelResult {
            message,
            usage: self.usage,
        })
    }
}
pub fn append(out: &mut String, text: &str, limit: usize) -> Result<()> {
    if text.len() > limit.saturating_sub(out.len()) {
        return Err(Error::new("ResponseLimit"));
    }
    out.push_str(text);
    Ok(())
}
/// Display-only reasoning carried by provider extensions. The normalized
/// `reasoning`/`reasoning_content` string wins when both forms are present;
/// `reasoning_details` is the fallback for providers that stream only the
/// structured form. Unknown detail kinds (encrypted reasoning) carry no text.
fn append_reasoning(out: &mut String, delta: &Value) -> Result<()> {
    if let Some(text) = optional(delta, "reasoning")?.or(optional(delta, "reasoning_content")?) {
        return append(out, text, conversation::TEXT_LIMIT);
    }
    let Some(details) = delta.get("reasoning_details").filter(|v| !v.is_null()) else {
        return Ok(());
    };
    for detail in details.as_array().ok_or(Error::new("InvalidResponse"))? {
        let key = match detail.get("type").and_then(Value::as_str) {
            Some("reasoning.text") => "text",
            Some("reasoning.summary") => "summary",
            _ => continue,
        };
        if let Some(text) = optional(detail, key)? {
            append(out, text, conversation::TEXT_LIMIT)?;
        }
    }
    Ok(())
}
/// A terminal accounting frame: repeats the finish reason without new output.
/// OpenRouter attaches usage to such a frame after the finish-bearing chunk.
fn accounting(value: &Value, finish: &str) -> Result<bool> {
    if value.get("index").and_then(Value::as_u64) != Some(0)
        || optional(value, "finish_reason")? != Some(finish)
    {
        return Ok(false);
    }
    let Some(delta) = value.get("delta").filter(|v| v.is_object()) else {
        return Ok(false);
    };
    if delta.get("tool_calls").is_some_and(|v| !v.is_null())
        || delta
            .get("content")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    {
        return Ok(false);
    }
    Ok(matches!(optional(delta, "role")?, None | Some("assistant")))
}
pub fn optional<'a>(value: &'a Value, name: &str) -> Result<Option<&'a str>> {
    value
        .get(name)
        .filter(|v| !v.is_null())
        .map(|v| v.as_str().ok_or(Error::new("InvalidResponse")))
        .transpose()
}
pub fn request(
    model: &str,
    messages: &[Message],
    tools: bool,
    max_tokens: Option<u32>,
    extra: Option<&Map<String, Value>>,
    effort: Option<crate::config::Effort>,
) -> Result<Vec<u8>> {
    if messages.iter().any(|m| m.provider_state.is_some()) {
        return Err(Error::new("IncompatibleContinuation"));
    }
    let mut request = json!({"model":model,"messages":messages,"stream":true,"stream_options":{"include_usage":true}});
    if let Some(count) = max_tokens {
        request["max_tokens"] = count.into();
    }
    if let Some(value) = effort.and_then(crate::config::Effort::wire) {
        request["reasoning_effort"] = value.into();
    }
    if tools {
        request["tools"] = json!([{"type":"function","function":conversation::shell_schema()}]);
    }
    if let Some(extra) = extra {
        let body = request
            .as_object_mut()
            .ok_or(Error::new("InvalidExtraBody"))?;
        for (key, value) in extra {
            body.insert(key.clone(), value.clone());
        }
    }
    json::encode(&request, 4 * 1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Effort;
    #[test]
    fn reasoning_effort_is_encoded_and_default_is_omitted() {
        let message = Message::text(Role::User, "hi".into());
        let body = request(
            "m",
            std::slice::from_ref(&message),
            false,
            Some(16),
            None,
            Some(Effort::Low),
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["reasoning_effort"], "low");
        let body = request(
            "m",
            std::slice::from_ref(&message),
            false,
            Some(16),
            None,
            Some(Effort::Disabled),
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["reasoning_effort"], "none");
        let body = request("m", &[message], false, None, None, Some(Effort::Default)).unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("reasoning_effort"));
        // No limit is sent unless the profile sets one.
        assert!(!String::from_utf8_lossy(&body).contains("max_tokens"));
    }
    #[test]
    fn usage_cache_details_are_recorded_as_a_prompt_breakdown() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"total_tokens\":110,\"prompt_tokens_details\":{\"cached_tokens\":40,\"cache_write_tokens\":20}}}\n\n",
            "data: [DONE]\n\n",
        );
        let mut decoder = Decoder::default();
        decoder.feed(stream.as_bytes()).unwrap();
        let usage = decoder.result().unwrap().usage.unwrap();
        assert_eq!(usage.cached_tokens, Some(40));
        assert_eq!(usage.cache_write_tokens, Some(20));
    }
    #[test]
    fn terminal_and_every_split() {
        let stream=b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        for width in 1..=stream.len() {
            let mut d = Decoder::default();
            for chunk in stream.chunks(width) {
                d.feed(chunk).unwrap();
            }
            assert_eq!(
                d.result().unwrap().message.content.as_deref(),
                Some("hello")
            );
            assert!(d.feed(b"oops").is_err());
        }
        let mut d = Decoder::default();
        d.feed(&stream[..stream.len() - 14]).unwrap();
        assert!(d.result().is_err());
    }
    #[test]
    fn entire_batch_must_validate() {
        let calls = json!([{"index":0,"id":"ok","function":{"name":"shell","arguments":"{\"command\":\"pwd\",\"cwd\":\".\"}"}},{"index":1,"id":"bad","function":{"name":"shell","arguments":"{}"}}]);
        let event = json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
        let stream = format!("data: {event}\n\ndata: [DONE]\n\n");
        let mut d = Decoder::default();
        d.feed(stream.as_bytes()).unwrap();
        assert!(d.result().is_err());
    }
    #[test]
    fn openrouter_terminal_usage_frame() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\",\"role\":\"assistant\"},\"finish_reason\":\"stop\",\"native_finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1,\"total_tokens\":6,\"cost\":0.1}}\n\n",
            "data: [DONE]\n\n",
        );
        let mut d = Decoder::default();
        d.feed(stream.as_bytes()).unwrap();
        let result = d.result().unwrap();
        assert_eq!(result.message.content.as_deref(), Some("hello"));
        assert_eq!(result.usage.unwrap().total_tokens, 6);
    }
    #[test]
    fn reasoning_deltas_are_stored_and_replayed() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"think\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"think\"}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"ing\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.summary\",\"summary\":\" more\"},{\"type\":\"reasoning.encrypted\",\"data\":\"opaque\"}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let mut d = Decoder::default();
        d.feed(stream.as_bytes()).unwrap();
        let result = d.result().unwrap();
        assert_eq!(d.reasoning(), "thinking more");
        assert_eq!(result.message.content.as_deref(), Some("answer"));
        assert_eq!(result.message.reasoning.as_deref(), Some("thinking more"));
        let body = request(
            "m",
            std::slice::from_ref(&result.message),
            false,
            Some(16),
            None,
            None,
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["messages"][0]["reasoning"], "thinking more");
    }
    #[test]
    fn content_after_terminal_event_is_rejected() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"b\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let mut d = Decoder::default();
        assert!(d.feed(stream.as_bytes()).is_err());
    }
}
