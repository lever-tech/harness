use crate::{
    conversation::{self, Call, Message, ModelResult, Role, Usage},
    error::{Error, Result},
    json::{self, field},
    sse,
};
use serde_json::{Value, json};

#[derive(Default)]
struct Partial {
    id: String,
    name: String,
    arguments: String,
}
pub struct Decoder {
    framing: sse::Decoder,
    content: String,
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
                return Err(Error::new("IncompleteResponse"));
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
            self.usage = Some(serde_json::from_value(usage.clone())?);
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
        if choices.len() != 1 || choices[0]["index"].as_u64() != Some(0) || self.finish.is_some() {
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
        for key in [
            "refusal",
            "function_call",
            "reasoning",
            "reasoning_content",
            "reasoning_details",
        ] {
            if delta.get(key).is_some_and(|v| !v.is_null()) {
                return Err(Error::new("UnsupportedResponse"));
            }
        }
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
                return Err(Error::new("IncompleteResponse"));
            }
            self.finish = Some(reason.into());
        }
        Ok(())
    }
    pub fn result(&self) -> Result<ModelResult> {
        if !self.done {
            return Err(Error::new("IncompleteResponse"));
        }
        let mut message = Message::text(Role::Assistant, self.content.clone());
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
pub fn optional<'a>(value: &'a Value, name: &str) -> Result<Option<&'a str>> {
    value
        .get(name)
        .filter(|v| !v.is_null())
        .map(|v| v.as_str().ok_or(Error::new("InvalidResponse")))
        .transpose()
}
pub fn request(model: &str, messages: &[Message], tools: bool, max_tokens: u32) -> Result<Vec<u8>> {
    if messages.iter().any(|m| m.provider_state.is_some()) {
        return Err(Error::new("IncompatibleContinuation"));
    }
    let mut request = json!({"model":model,"messages":messages,"stream":true,"stream_options":{"include_usage":true},"max_tokens":max_tokens});
    if tools {
        request["tools"] = json!([{"type":"function","function":conversation::shell_schema()}]);
    }
    json::encode(&request, 4 * 1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
