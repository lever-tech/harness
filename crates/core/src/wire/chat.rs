use super::{
    Decode, Effort, ITEM_LIMIT, ModelResult, Prefix, REPLAY_LIMIT, Reasoning, Request, Streamed,
    Target, Wire, append, bounded,
};
use crate::{
    conversation::{self, Call, Function, Message, Replay, Role},
    json::{self, field, optional, present},
    usage::{Speed, Usage},
};
use crate::{
    digest::Digest,
    error::{Error, Result},
    media::{Media, Urls},
    sse,
};
use serde_json::{Map, Value, json};

#[derive(Default)]
pub struct Decoder {
    /// The reasoning trace is recorded with the assistant message and
    /// replayed on later requests.
    out: Streamed,
    /// `reasoning_details` with their fragments joined, and the bytes the
    /// fragments took.
    details: Vec<Value>,
    retained: usize,
    /// Tool calls by index, built from fragments, and whether their
    /// arguments passed the limit.
    calls: Vec<Option<(Call, bool)>>,
    finish: Option<String>,
    done: bool,
    usage: Option<Usage>,
    speed: Speed,
}
impl Decode for Decoder {
    const LIMIT: usize = 256 * 1024;
    fn event(&mut self, event: sse::Event) -> Result<bool> {
        if !matches!(event.name.as_str(), "" | "message") {
            return Err(Error::new("InvalidStream"));
        }
        self.data(&event.data)?;
        Ok(self.done)
    }
    fn accounting(&mut self, event: sse::Event) -> Result<bool> {
        if !matches!(event.name.as_str(), "" | "message") {
            return Err(Error::new("InvalidStream"));
        }
        if event.data.as_slice() == b"[DONE]" {
            if self.finish.is_none() {
                return Err(Error::new("IncompleteStream"));
            }
            self.done = true;
            return Ok(true);
        }
        let chunk = json::value(&event.data)?;
        if present(&chunk, "error").is_some() {
            return Err(Error::new("ProviderError"));
        }
        self.count(&chunk)?;
        let choices = match chunk.get("choices") {
            None | Some(Value::Null) => return Ok(false),
            Some(Value::Array(choices)) => choices,
            Some(_) => return Err(Error::new("InvalidStream")),
        };
        match (choices.as_slice(), self.finish.as_deref()) {
            ([], _) => {}
            ([choice], Some(finish)) if accounting(choice, finish)? => {}
            ([choice], None) if choice["index"].as_u64() == Some(0) => {
                let delta = field(choice, "delta")?;
                if !delta.is_object()
                    || optional(delta, "role")?.is_some_and(|role| role != "assistant")
                {
                    return Err(Error::new("InvalidStream"));
                }
                if let Some(reason) = optional(choice, "finish_reason")? {
                    if reason.is_empty() {
                        return Err(Error::new("InvalidStream"));
                    }
                    self.finish = Some(reason.into());
                }
            }
            _ => return Err(Error::new("InvalidStream")),
        }
        Ok(false)
    }
    fn terminal(&self) -> bool {
        self.done
    }
    fn rejection(&self) -> Option<Error> {
        self.finish
            .as_deref()
            .is_some_and(|reason| !matches!(reason, "stop" | "tool_calls"))
            .then(|| Error::new("IncompleteResponse"))
    }
    fn usage(&self) -> Result<Option<Usage>> {
        Ok(self.usage)
    }
    fn out(&self) -> &Streamed {
        &self.out
    }
    fn result(&self) -> Result<ModelResult> {
        if let Some(error) = self.rejection() {
            return Err(error);
        }
        if !self.done {
            // Missing [DONE] is retryable only without a semantic rejection.
            return Err(Error::new("IncompleteStream"));
        }
        let mut message = Message::text(Role::Assistant, self.out.content.clone());
        message.reasoning = (!self.out.reasoning.is_empty()).then(|| self.out.reasoning.clone());
        message.provider_state = (!self.details.is_empty())
            .then(|| Replay::new(Wire::ChatCompletions, self.details.clone()));
        validate_replay(&message).map_err(|_| Error::new("InvalidResponse"))?;
        let mut replaced = Vec::new();
        for call in &self.calls {
            let (mut call, long) = call.clone().ok_or(Error::new("InvalidToolCall"))?;
            if let Some(why) = conversation::repair(&mut call.function.arguments, long) {
                replaced.push((call.id.clone(), why));
            }
            message.tool_calls.push(call);
        }
        // A finish that contradicts the calls is the provider's own
        // word: the same request gets it again, so it is final (TRN07).
        if (self.finish.as_deref() == Some("tool_calls")) == message.tool_calls.is_empty() {
            return Err(Error::new("InconsistentFinish"));
        }
        conversation::validate_calls(&message.tool_calls)?;
        if self.out.content.trim().is_empty() && message.tool_calls.is_empty() {
            return Err(Error::new(Error::EMPTY_RESPONSE));
        }
        Ok(ModelResult {
            message,
            usage: self.usage,
            speed: self.speed,
            replaced,
        })
    }
}
impl Decoder {
    fn data(&mut self, bytes: &[u8]) -> Result<()> {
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
        if let Some(error) = present(&chunk, "error") {
            // OpenAI nests the words; some servers send them alone (TRN05).
            let _ = error;
            self.out.failure = Some(crate::diagnostic::Provider::parse(&chunk));
            return Err(Error::new("ProviderError"));
        }
        self.count(&chunk)?;
        // llama.cpp's server times the request in its last chunk.
        if let Some(timings) = present(&chunk, "timings") {
            self.speed = Speed::timings(timings);
        }
        // A frame with no choices carries no output: OpenAI's usage-only
        // frame, or a provider's bare terminator. Usage was recorded above,
        // so there is nothing left to append, and an absent or null list is
        // the same emptiness.
        let choices: &[Value] = match chunk.get("choices") {
            None | Some(Value::Null) => &[],
            Some(Value::Array(choices)) => choices,
            Some(_) => return Err(Error::new("InvalidStream")),
        };
        match (choices, self.finish.as_deref()) {
            ([], _) => Ok(()),
            // OpenRouter ends a stream with a usage frame whose single choice
            // repeats the terminal finish_reason and carries no output, instead
            // of the empty choices array OpenAI uses. Accept only that shape as
            // accounting; anything else after the terminal event is invalid.
            ([choice], Some(finish)) if accounting(choice, finish)? => Ok(()),
            ([choice], None) if choice["index"].as_u64() == Some(0) => self.choice(choice),
            _ => Err(Error::new("InvalidStream")),
        }
    }
    fn count(&mut self, chunk: &Value) -> Result<()> {
        let Some(usage) = present(chunk, "usage") else {
            return Ok(());
        };
        let usage = Usage::parse(usage)?;
        self.usage = Some(match self.usage {
            // Some providers account twice: on the frame that ends the reply
            // and again after it (OpenCode Go). The repeat may fill in a
            // breakdown the first frame left out, such as the cache counts;
            // it may not change a count already reported.
            Some(first) => first.refine(usage).ok_or(Error::new("InvalidStream"))?,
            None => usage,
        });
        Ok(())
    }
    fn choice(&mut self, choice: &Value) -> Result<()> {
        let delta = field(choice, "delta")?;
        if !delta.is_object() || optional(delta, "role")?.is_some_and(|v| v != "assistant") {
            return Err(Error::new("InvalidStream"));
        }
        if present(delta, "refusal").is_some() {
            return Err(Error::new("ProviderRefusal"));
        }
        // The legacy `function_call` delta is a shape this wire does not carry.
        if present(delta, "function_call").is_some() {
            return Err(Error::new("UnsupportedResponse"));
        }
        // Reasoning traces are provider extensions the harness displays, records,
        // and replays. They are bounded like content and tolerated, not
        // rejected, so reasoning-capable providers work.
        append_reasoning(&mut self.out.reasoning, delta)?;
        self.details(delta)?;
        if let Some(content) = optional(delta, "content")? {
            append(&mut self.out.content, content, conversation::TEXT_LIMIT)?;
        }
        if let Some(calls) = present(delta, "tool_calls") {
            for call in calls.as_array().ok_or(Error::new("InvalidToolCall"))? {
                self.call(call)?;
            }
        }
        if let Some(reason) = optional(choice, "finish_reason")? {
            if reason.is_empty() {
                // Preserve rejection of a malformed finish without treating
                // it as a billable semantic end.
                return Err(Error::new("IncompleteResponse"));
            }
            // Defer semantic rejection until [DONE] and trailing framing have
            // been read; the following accounting chunk may contain its bill.
            self.finish = Some(reason.into());
        }
        Ok(())
    }
    /// Structured reasoning, kept to send back as it came: Claude's thinking
    /// carries a signature, without which the next request cannot return it. A
    /// `reasoning.` fragment with the index and type of the detail before it
    /// extends that detail: its text joins, and its other fields replace. Any
    /// other `reasoning.` fragment starts a detail; a detail of another type is
    /// skipped, neither kept nor sent back.
    fn details(&mut self, delta: &Value) -> Result<()> {
        let Some(details) = present(delta, "reasoning_details") else {
            return Ok(());
        };
        for detail in details.as_array().ok_or(Error::new("InvalidResponse"))? {
            let fields = detail.as_object().ok_or(Error::new("InvalidResponse"))?;
            if !reasoning_type(detail) {
                continue;
            }
            let bytes = json::encode(detail, REPLAY_LIMIT)?.len();
            if bytes > REPLAY_LIMIT - self.retained {
                return Err(Error::new("ResponseLimit"));
            }
            self.retained += bytes;
            let index = fields.get("index").filter(|index| !index.is_null());
            let (count, last) = (self.details.len(), self.details.last_mut());
            let same = |last: &&mut Value| {
                index.is_some()
                    && last.get("index") == index
                    && last.get("type") == fields.get("type")
            };
            match last.filter(same) {
                Some(last) => join(last, fields),
                None if count == ITEM_LIMIT => {
                    return Err(Error::new("ResponseLimit"));
                }
                None => self.details.push(detail.clone()),
            }
        }
        Ok(())
    }
    fn call(&mut self, value: &Value) -> Result<()> {
        let index = field(value, "index")?
            .as_u64()
            .filter(|&n| n < conversation::CALL_LIMIT as u64)
            .ok_or(Error::new("ToolLimit"))? as usize;
        if optional(value, "type")?.is_some_and(|v| v != "function") {
            return Err(Error::new("UnsupportedTool"));
        }
        self.calls
            .resize_with(self.calls.len().max(index + 1), || None);
        let (call, long) = self.calls[index].get_or_insert_default();
        // Some servers repeat the whole id and name on every fragment, so
        // these replace, as OpenAI's own client does; arguments append. Each
        // event is bounded, and `Call::validate` checks the final lengths.
        if let Some(id) = optional(value, "id")?.filter(|id| !id.is_empty()) {
            call.id = id.into();
        }
        let Some(function) = present(value, "function") else {
            return Ok(());
        };
        if !function.is_object() {
            return Err(Error::new("InvalidToolCall"));
        }
        let Function { name, arguments } = &mut call.function;
        if let Some(text) = optional(function, "name")?.filter(|name| !name.is_empty()) {
            *name = text.into();
        }
        // Arguments past the limit are dropped; `repair` replaces them.
        if let Some(text) = optional(function, "arguments")? {
            self.out.arguments += text.len();
            *long |= append(arguments, text, conversation::ARGUMENT_LIMIT).is_err();
        }
        Ok(())
    }
}
/// Display-only reasoning carried by provider extensions. The normalized
/// `reasoning`/`reasoning_content` string wins when both forms are present;
/// `reasoning_details` is the fallback for providers that stream only the
/// structured form. Unknown detail kinds (encrypted reasoning) carry no text.
fn append_reasoning(out: &mut String, delta: &Value) -> Result<()> {
    if let Some(text) = optional(delta, "reasoning")?.or(optional(delta, "reasoning_content")?) {
        return append(out, text, conversation::TEXT_LIMIT);
    }
    let Some(details) = present(delta, "reasoning_details") else {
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
/// Adds a fragment's fields to its detail: text joins, and any other value
/// that is not null replaces.
fn join(detail: &mut Value, fields: &Map<String, Value>) {
    for (key, value) in fields.iter().filter(|(_, value)| !value.is_null()) {
        match (&mut detail[key.as_str()], value) {
            (Value::String(text), Value::String(more))
                if matches!(key.as_str(), "text" | "summary" | "data") =>
            {
                text.push_str(more)
            }
            (old, value) => *old = value.clone(),
        }
    }
}
fn reasoning_type(detail: &Value) -> bool {
    (detail["type"].as_str()).is_some_and(|kind| kind.starts_with("reasoning."))
}
/// A reply's state on this wire is its `reasoning_details` as the stream
/// built them: objects of a `reasoning.` type, within the limits of a reply.
pub fn validate_replay(message: &Message) -> Result<()> {
    let Some(replay) = &message.provider_state else {
        return Ok(());
    };
    let items = &replay.output;
    if message.role != Role::Assistant
        || items.is_empty()
        || !items.iter().all(reasoning_type)
        || !bounded(items)
    {
        return Err(Error::new("IncompatibleContinuation"));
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
    let reasoning = ["reasoning", "reasoning_content", "reasoning_details"]
        .iter()
        .any(|key| {
            present(delta, key).is_some_and(|value| match value {
                Value::String(text) => !text.is_empty(),
                Value::Array(items) => !items.is_empty(),
                _ => true,
            })
        });
    if reasoning
        || present(delta, "refusal").is_some()
        || present(delta, "function_call").is_some()
        || present(delta, "tool_calls").is_some()
        || delta
            .get("content")
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    {
        return Ok(false);
    }
    Ok(matches!(optional(delta, "role")?, None | Some("assistant")))
}
/// The request body without `extra_body`, which the caller merges, and the
/// hash of all it sends: the `Prefix` of its reply.
pub fn request(
    to: &Target,
    tools: Vec<Value>,
    messages: &[Message],
    urls: &mut Urls,
    digest: Digest,
) -> Result<Request> {
    let &Target {
        model,
        max_tokens,
        effort,
        reasoning,
        ..
    } = to;
    for message in messages {
        validate_replay(message)?;
    }
    let tools: Vec<_> = (tools.into_iter())
        .map(|tool| json!({"type":"function","function":tool}))
        .collect();
    let tools = Value::from(tools);
    let mut prefix = Prefix::new(&tools, digest);
    // Tool messages are text only: the files of a batch of calls follow it
    // in one user message.
    let mut wired = Vec::new();
    let mut viewed = Vec::new();
    let mut unsent = 0;
    for (index, message) in messages.iter().enumerate() {
        let mut value = wire(message, urls);
        // A reply's details, signatures and all, go back only after the
        // prefix they came after; else its text, which is all some
        // providers stream, under the name the backend reads it by.
        let state = message.provider_state.as_ref();
        let thought = match (
            state.filter(|replay| prefix.holds(replay)),
            &message.reasoning,
        ) {
            (Some(replay), _) => {
                value["reasoning_details"] = replay.output.clone().into();
                message.reasoning.as_deref()
            }
            (None, Some(text)) => {
                value[reasoning.field()] = text.as_str().into();
                Some(text.as_str())
            }
            (None, None) => {
                unsent += state.is_some_and(|r| r.prefix.is_some()) as usize;
                None
            }
        };
        // A thinking-mode gateway checks every replayed assistant message for
        // the field, so one that carried no reasoning says so with an empty
        // one rather than leaving it out.
        if reasoning == Reasoning::Content && message.role == Role::Assistant {
            value[reasoning.field()] = thought.unwrap_or_default().into();
        }
        prefix.add(&value);
        wired.push(value);
        if message.role == Role::Tool {
            let id = message.tool_call_id.as_deref().unwrap_or_default();
            viewed.extend(
                message
                    .files
                    .iter()
                    .map(|file| (format!("call {id}: "), file)),
            );
        }
        let next = messages.get(index + 1);
        if next.is_none_or(|m| m.role != Role::Tool) && !viewed.is_empty() {
            let content = parts("", viewed.drain(..), urls);
            let value = json!({"role":"user","content":content});
            prefix.add(&value);
            wired.push(value);
        }
    }
    let messages = wired;
    let mut request = json!({"model":model,"messages":messages,"stream":true,"stream_options":{"include_usage":true},
        "tools":tools});
    if let Some(count) = max_tokens {
        request["max_tokens"] = count.into();
    }
    if let Some(value) = effort.and_then(Effort::wire) {
        request["reasoning_effort"] = value.into();
    }
    Ok(Request {
        body: request,
        prefix: Some(prefix.hash()),
        unsent,
    })
}

/// A message as the wire takes it: without the tool result's record or its
/// reasoning (see `request`). A user message's files follow its text.
fn wire(message: &Message, urls: &mut Urls) -> Value {
    let mut value = json!({"role":message.role});
    if let Some(content) = &message.content {
        value["content"] = content.as_str().into();
    }
    if message.role == Role::User && !message.files.is_empty() {
        let text = message.content.as_deref().unwrap_or_default();
        let files = message.files.iter().map(|file| (String::new(), file));
        value["content"] = parts(text, files, urls).into();
    }
    if !message.tool_calls.is_empty() {
        value["tool_calls"] = json!(message.tool_calls);
    }
    if let Some(id) = &message.tool_call_id {
        value["tool_call_id"] = id.as_str().into();
    }
    value
}

/// Content parts: `text`, then each file's label after its prefix, and the
/// file.
fn parts<'a>(
    text: &str,
    files: impl Iterator<Item = (String, &'a Media)>,
    urls: &mut Urls,
) -> Vec<Value> {
    let part = |text: &str| json!({"type":"text","text":text});
    let mut parts: Vec<_> = (!text.is_empty()).then(|| part(text)).into_iter().collect();
    for (prefix, file) in files {
        parts.push(part(&(prefix + &file.label())));
        let url = urls.take(&file.sha256);
        parts.push(match file.kind.pixels() {
            true => json!({"type":"image_url","image_url":{"url":url}}),
            false => json!({"type":"file","file":{"filename":file.filename(),"file_data":url}}),
        });
    }
    parts
}

#[cfg(test)]
mod tests {
    include!("chat/tests_0.rs");
}
