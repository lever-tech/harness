//! Responses owns its opaque continuation; it is never converted to another wire.
use super::{Decode, Effort, ModelResult, REPLAY_LIMIT, Replaced, Streamed, Wire, append, bounded};
use crate::{
    conversation::{self, Call, CallKind, Function, Message, Replay, Role},
    json::{self, field, present, text},
    usage::Usage,
};
use crate::{
    error::{Error, Result},
    media::{Media, Urls},
    sse,
};
use serde_json::{Value, json};
use std::collections::HashSet;

/// An output item: streamed until its final form arrives. Only final items
/// are recorded and run; streamed tool arguments are ignored.
struct Slot {
    id: String,
    kind: String,
    item: Option<Value>,
}
#[derive(Default)]
pub struct Decoder {
    id: Option<String>,
    slots: Vec<Slot>,
    /// The reasoning is a display-only summary: the item itself stays in the
    /// opaque replay.
    out: Streamed,
    retained: usize,
    usage: Option<Usage>,
    /// The reply, set by `response.completed`.
    reply: Option<(Message, Replaced)>,
    /// A valid response.incomplete is terminal without a usable reply.
    incomplete: bool,
}
impl Decode for Decoder {
    const LIMIT: usize = REPLAY_LIMIT;
    fn event(&mut self, event: sse::Event) -> Result<bool> {
        let value = json::value(&event.data)?;
        let name = text(&value, "type")?;
        if !matches!(event.name.as_str(), "" | "message") && event.name != name {
            return Err(Error::new("InvalidStream"));
        }
        self.data(&value, name)?;
        Ok(self.terminal())
    }
    fn accounting(&mut self, event: sse::Event) -> Result<bool> {
        let value = json::value(&event.data)?;
        let name = text(&value, "type")?;
        if !matches!(event.name.as_str(), "" | "message") && event.name != name {
            return Err(Error::new("InvalidStream"));
        }
        match name {
            "error" => {
                self.out.failure = Some(crate::diagnostic::Provider::parse(&value));
                Err(Error::new("ProviderError"))
            }
            "response.created" if self.id.is_none() => {
                self.id = Some(id(field(&value, "response")?, "id")?.into());
                Ok(false)
            }
            _ if self.id.is_none() || name == "response.created" => {
                Err(Error::new("InvalidStream"))
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                self.end(field(&value, "response")?, name)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
    fn terminal(&self) -> bool {
        self.reply.is_some() || self.incomplete
    }
    fn rejection(&self) -> Option<Error> {
        self.incomplete.then(|| Error::new("IncompleteResponse"))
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
        // Without a terminal event the stream is transiently incomplete,
        // unlike the provider's own semantic end above.
        let (message, replaced) = self.reply.clone().ok_or(Error::new("IncompleteStream"))?;
        // Fresh replies must answer or call a tool. Replay assembly keeps the
        // historical rule so already-recorded whitespace answers still load.
        if message
            .content
            .as_deref()
            .is_some_and(|text| text.trim().is_empty())
            && message.tool_calls.is_empty()
        {
            return Err(Error::new(Error::EMPTY_RESPONSE));
        }
        Ok(ModelResult {
            message,
            usage: self.usage,
            speed: Default::default(),
            replaced,
        })
    }
}
impl Decoder {
    fn data(&mut self, value: &Value, name: &str) -> Result<()> {
        let started = self.id.is_some();
        match name {
            "error" | "response.failed" => {
                let error = match name {
                    "error" => value,
                    _ => &value["response"]["error"],
                };
                self.out.failure = Some(crate::diagnostic::Provider::parse(error));
                Err(Error::new("ProviderError"))
            }
            // Streamed before the item that holds it.
            "response.refusal.delta" | "response.refusal.done" => {
                Err(Error::new("ProviderRefusal"))
            }
            "response.created" if !started => {
                self.id = Some(id(field(value, "response")?, "id")?.into());
                Ok(())
            }
            _ if !started || name == "response.created" => Err(Error::new("InvalidStream")),
            "response.incomplete" => {
                self.end(field(value, "response")?, name)?;
                self.incomplete = true;
                Ok(())
            }
            "response.output_item.added" => self.added(value),
            "response.output_item.done" => self.finished(value),
            "response.output_text.delta" => self.delta(value, "message"),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.delta(value, "reasoning")
            }
            "response.completed" => self.completed(field(value, "response")?),
            // Parts are shown apart, as `summary` joins them on replay.
            "response.reasoning_summary_part.added" if !self.out.reasoning.is_empty() => {
                append(&mut self.out.reasoning, "\n\n", conversation::TEXT_LIMIT)
            }
            // Counted only to time the stream: the final item is what runs.
            "response.function_call_arguments.delta" => {
                self.out.arguments += value
                    .get("delta")
                    .and_then(Value::as_str)
                    .map_or(0, str::len);
                Ok(())
            }
            // Done markers, metadata, and the event types the API adds: the
            // final items in `response.completed` are what counts.
            _ => Ok(()),
        }
    }
    /// Shared terminal identity/status validation for ordinary incomplete
    /// replies and accounting-only refreshes. Neither admits malformed usage.
    fn end(&mut self, response: &Value, name: &str) -> Result<()> {
        if self.id.as_deref() != Some(text(response, "id")?) {
            return Err(Error::new("ConflictingResponse"));
        }
        self.count(response)?;
        if name == "response.failed" || present(response, "error").is_some() {
            self.out.failure = Some(crate::diagnostic::Provider::parse(response));
            return Err(Error::new("ProviderError"));
        }
        let status = if name == "response.completed" {
            "completed"
        } else {
            "incomplete"
        };
        if json::optional(response, "status")?.is_some_and(|value| value != status) {
            return Err(Error::new("InvalidStream"));
        }
        Ok(())
    }
    fn added(&mut self, value: &Value) -> Result<()> {
        let item = field(value, "item")?;
        let item_id = id(item, "id")?;
        if super::index(value, "output_index")? != self.slots.len()
            || self.slots.iter().any(|s| s.id == item_id)
        {
            return Err(Error::new("InvalidResponseItem"));
        }
        self.slots.push(Slot {
            id: item_id.into(),
            kind: item_kind(item)?.into(),
            item: None,
        });
        Ok(())
    }
    fn finished(&mut self, value: &Value) -> Result<()> {
        let item = field(value, "item")?;
        let bytes = json::encode(item, REPLAY_LIMIT)?.len();
        if bytes > REPLAY_LIMIT - self.retained {
            return Err(Error::new("ResponseLimit"));
        }
        let slot = self.streaming(value, id(item, "id")?)?;
        if slot.kind != item_kind(item)? {
            return Err(Error::new("ConflictingResponse"));
        }
        slot.item = Some(item.clone());
        self.retained += bytes;
        Ok(())
    }
    fn delta(&mut self, value: &Value, kind: &str) -> Result<()> {
        if self.streaming(value, text(value, "item_id")?)?.kind != kind {
            return Err(Error::new("InvalidStream"));
        }
        let out = match kind {
            "message" => &mut self.out.content,
            _ => &mut self.out.reasoning,
        };
        append(out, text(value, "delta")?, conversation::TEXT_LIMIT)
    }
    fn completed(&mut self, response: &Value) -> Result<()> {
        if self.id.as_deref() != Some(text(response, "id")?) {
            return Err(Error::new("ConflictingResponse"));
        }
        self.count(response)?;
        if json::optional(response, "status")?.is_some_and(|s| s != "completed")
            || present(response, "error").is_some()
            || present(response, "incomplete_details").is_some()
        {
            return Err(Error::new("IncompleteResponse"));
        }
        self.reconcile(response)?;
        let (items, replaced) = self.items()?;
        let message = assemble(&items)?;
        let content = message.content.as_deref().unwrap_or("");
        if !self.out.content.is_empty() && self.out.content != content {
            return Err(Error::new("ConflictingResponse"));
        }
        self.out.content = content.into();
        self.reply = Some((message, replaced));
        Ok(())
    }
    fn reconcile(&mut self, response: &Value) -> Result<()> {
        let Some(output) = present(response, "output") else {
            return Ok(());
        };
        let output = output.as_array().ok_or(Error::new("InvalidResponse"))?;
        if !bounded(output) {
            return Err(Error::new("ResponseLimit"));
        }
        if output.len() < self.slots.len() {
            return Err(Error::new("ConflictingResponse"));
        }
        let mut ids = HashSet::new();
        for (index, item) in output.iter().enumerate() {
            let id = id(item, "id")?;
            let kind = item_kind(item)?;
            if !ids.insert(id) {
                return Err(Error::new("DuplicateResponseItem"));
            }
            if let Some(slot) = self.slots.get_mut(index) {
                if slot.id != id || slot.kind != kind {
                    return Err(Error::new("ConflictingResponse"));
                }
                if let Some(prior) = &slot.item {
                    let fields = prior.as_object().ok_or(Error::new("InvalidResponseItem"))?;
                    for (key, value) in fields {
                        let enrichment = kind == "reasoning"
                            && key == "encrypted_content"
                            && (value.is_null() || value.as_str() == Some(""));
                        if !enrichment && item.get(key) != Some(value) {
                            return Err(Error::new("ConflictingResponse"));
                        }
                    }
                }
                slot.item = Some(item.clone());
            } else {
                self.slots.push(Slot {
                    id: id.into(),
                    kind: kind.into(),
                    item: Some(item.clone()),
                });
            }
        }
        self.retained = json::encode(output, REPLAY_LIMIT)?.len();
        Ok(())
    }

    fn count(&mut self, response: &Value) -> Result<()> {
        if let Some(value) = present(response, "usage") {
            self.usage = Some(Usage::parse(value)?);
        }
        Ok(())
    }
    fn streaming(&mut self, value: &Value, id: &str) -> Result<&mut Slot> {
        let slot = self
            .slots
            .get_mut(super::index(value, "output_index")?)
            .ok_or(Error::new("InvalidStream"))?;
        if slot.id != id || slot.item.is_some() {
            return Err(Error::new("InvalidStream"));
        }
        Ok(slot)
    }
    /// The final items, with the arguments of each call `repair` replaced,
    /// by call ID, and why.
    fn items(&self) -> Result<(Vec<Value>, Replaced)> {
        if self.slots.is_empty() {
            return Err(Error::new(Error::EMPTY_RESPONSE));
        }
        let mut items: Vec<Value> = (self.slots.iter())
            .map(|s| s.item.clone().ok_or(Error::new(Error::EMPTY_RESPONSE)))
            .collect::<Result<_>>()?;
        let mut replaced = Vec::new();
        for item in items
            .iter_mut()
            .filter(|item| item["type"] == "function_call")
        {
            let id = item["call_id"].as_str().unwrap_or_default().to_owned();
            if let Some(Value::String(arguments)) = item.get_mut("arguments") {
                replaced.extend(conversation::repair(arguments, false).map(|why| (id, why)));
            }
        }
        Ok((items, replaced))
    }
}
fn id<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    let id = text(value, key)?;
    if !crate::text::valid(id, 256) {
        return Err(Error::new("InvalidId"));
    }
    Ok(id)
}
fn item_kind(item: &Value) -> Result<&str> {
    let kind = text(item, "type")?;
    if !matches!(kind, "message" | "function_call" | "reasoning") {
        return Err(Error::new("UnsupportedResponseItem"));
    }
    Ok(kind)
}

/// Append an assistant message item's text. Anything but text, such as a
/// refusal, fails.
fn output_text(item: &Value, content: &mut String) -> Result<()> {
    if text(item, "role")? != "assistant" {
        return Err(Error::new("InvalidResponse"));
    }
    let parts = field(item, "content")?.as_array();
    for part in parts.ok_or(Error::new("InvalidResponse"))? {
        if text(part, "type")? != "output_text" {
            return Err(Error::new("ProviderRefusal"));
        }
        append(content, text(part, "text")?, conversation::TEXT_LIMIT)?;
    }
    Ok(())
}
fn assemble(items: &[Value]) -> Result<Message> {
    if !bounded(items) {
        return Err(Error::new("ResponseLimit"));
    }
    let mut message = Message::text(Role::Assistant, String::new());
    let mut ids = HashSet::new();
    for item in items {
        if !ids.insert(id(item, "id")?) {
            return Err(Error::new("DuplicateResponseItem"));
        }
        if json::optional(item, "status")?.is_some_and(|s| s != "completed") {
            return Err(Error::new("IncompleteResponse"));
        }
        match item_kind(item)? {
            "message" => output_text(item, message.content.as_mut().unwrap())?,
            "function_call" => message.tool_calls.push(Call {
                // A call ID the harness cannot send back is a dropped reply:
                // the same request can ask again, so it is retried.
                id: id(item, "call_id")
                    .map_err(|_| Error::new("InvalidToolCall"))?
                    .into(),
                kind: CallKind::Function,
                function: Function {
                    name: text(item, "name")?.into(),
                    arguments: text(item, "arguments")?.into(),
                },
            }),
            _ => {}
        }
    }
    conversation::validate_calls(&message.tool_calls)?;
    if message.content.as_deref() == Some("") && message.tool_calls.is_empty() {
        return Err(Error::new(Error::EMPTY_RESPONSE));
    }
    super::sealed(message, Replay::new(Wire::OpenaiResponses, items.to_vec()))
}
/// The request body without `extra_body`, which the caller merges.
pub fn request(
    model: &str,
    mut tools: Vec<Value>,
    messages: &[Message],
    urls: &mut Urls,
    max_tokens: Option<u32>,
    effort: Option<Effort>,
) -> Result<Value> {
    // The system message, always first, is the request's `instructions`.
    let (instructions, messages) = match messages {
        [system, rest @ ..] if system.role == Role::System => (system.content.as_deref(), rest),
        _ => (None, messages),
    };
    let mut input = Vec::new();
    for message in messages {
        validate_replay(message)?;
        let state = message.provider_state.as_ref();
        let output = state.map_or(&[][..], |replay| replay.output.as_slice());
        match message.role {
            // The provider's own items, exactly as they came.
            _ if !only_reasoning(output) => input.extend(output.iter().cloned()),
            Role::Assistant => {
                // Kept reasoning of an edited reply, then the reply itself.
                input.extend(output.iter().cloned());
                if message.content.as_deref().is_some_and(|c| !c.is_empty()) {
                    input.push(
                        json!({"type":"message","role":"assistant","content":message.content}),
                    );
                }
                for call in &message.tool_calls {
                    input.push(json!({"type":"function_call","call_id":call.id,"name":call.function.name,"arguments":call.function.arguments}));
                }
            }
            Role::Tool => {
                let mut output = json!(message.content);
                if !message.files.is_empty() {
                    output = parts(message.content.as_deref(), &message.files, urls, false).into();
                }
                input.push(json!({"type":"function_call_output","call_id":message.tool_call_id,"output":output}));
            }
            Role::System => return Err(Error::new("InvalidTranscript")),
            Role::User => {
                let mut content = json!(message.content);
                if !message.files.is_empty() {
                    content = parts(message.content.as_deref(), &message.files, urls, true).into();
                }
                input.push(json!({"type":"message","role":"user","content":content}));
            }
        }
    }
    for tool in &mut tools {
        tool["type"] = "function".into();
        tool["strict"] = false.into();
    }
    let mut request = json!({"model":model,"instructions":instructions.unwrap_or_default(),"input":input,"stream":true,"store":false,"include":["reasoning.encrypted_content"],"parallel_tool_calls":true,"tools":tools});
    if let Some(value) = effort.and_then(Effort::wire) {
        request["reasoning"] = json!({"effort": value});
    }
    if let Some(count) = max_tokens {
        request["max_output_tokens"] = count.into();
    }
    Ok(request)
}

/// Content parts: the text, then each file, after its label if `labeled`.
fn parts(text: Option<&str>, files: &[Media], urls: &mut Urls, labeled: bool) -> Vec<Value> {
    let part = |text: &str| json!({"type":"input_text","text":text});
    let text = text.filter(|text| !text.is_empty());
    let mut parts: Vec<_> = text.map(part).into_iter().collect();
    for file in files {
        if labeled {
            parts.push(part(&file.label()));
        }
        let url = urls.take(&file.sha256);
        parts.push(match file.kind.pixels() {
            true => json!({"type":"input_image","image_url":url}),
            false => json!({"type":"input_file","filename":file.filename(),"file_data":url}),
        });
    }
    parts
}

/// A reply's state is the provider's items, which must say exactly what the
/// message's text and calls say, or after an edit only its reasoning items.
pub fn validate_replay(message: &Message) -> Result<()> {
    super::replays(
        message,
        |items| only_reasoning(items).then_some(true),
        assemble,
    )
}
fn only_reasoning(items: &[Value]) -> bool {
    items.iter().all(|item| item["type"] == "reasoning")
}
/// The readable reasoning of a reply: `None` without reasoning items, empty
/// when the provider hid all of it. An item's summary says it; without one,
/// the item's `reasoning_text` content does.
pub fn summary(replay: &Replay) -> Option<String> {
    let items = replay.output.iter().filter(|i| i["type"] == "reasoning");
    let mut found = false;
    let mut parts = Vec::new();
    for item in items {
        found = true;
        let summary = item["summary"].as_array().map_or(&[][..], Vec::as_slice);
        match summary.is_empty() {
            false => parts.extend(summary.iter().filter_map(|part| part["text"].as_str())),
            true => {
                let content = item["content"].as_array().map_or(&[][..], Vec::as_slice);
                parts.extend(
                    (content.iter())
                        .filter(|part| part["type"] == "reasoning_text")
                        .filter_map(|part| part["text"].as_str()),
                );
            }
        }
    }
    found.then(|| parts.join("\n\n"))
}
#[cfg(test)]
mod tests {
    include!("responses/tests_0.rs");
}
