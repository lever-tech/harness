//! Responses owns its opaque continuation; it is never converted to another wire.
use super::{
    Decode, Effort, ModelResult, PROVIDER_REFUSAL, REPLAY_LIMIT, Replaced, Streamed, Wire, append,
    bounded, empty_reply, ensure_non_empty, incomplete, media_parts, state_bytes, typed_event,
};
use crate::{
    conversation::{self, Assistant, Call, CallKind, Function, Message, Replay},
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
    /// Whether this `function_call` slot's name has been recorded in `out.calls`.
    named: bool,
    /// Whether a `reasoning` slot has observed a summary `.done` marker since
    /// its last streamed reasoning delta.
    summary_done: bool,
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
    reply: Option<(Assistant, Replaced)>,
    /// A valid `response.incomplete` is terminal without a usable reply; holds
    /// `incomplete_details.reason` when provided.
    incomplete: Option<Option<String>>,
}
impl Decode for Decoder {
    const LIMIT: usize = REPLAY_LIMIT;
    fn event(&mut self, event: sse::Event) -> Result<bool> {
        typed_event(&event, |value, name| {
            self.data(value, name)?;
            Ok(self.terminal())
        })
    }
    fn terminal(&self) -> bool {
        self.reply.is_some() || self.incomplete.is_some()
    }
    fn rejection(&self) -> Option<Error> {
        let reason = self.incomplete.as_ref()?;
        match reason.as_deref() {
            Some("content_filter") => Some(Error::new(PROVIDER_REFUSAL)),
            reason => Some(incomplete(reason)),
        }
    }
    fn usage(&self) -> Result<Option<Usage>> {
        Ok(self.usage)
    }
    fn out(&self) -> &Streamed {
        &self.out
    }
    fn state(&self) -> [usize; 4] {
        let done = self.slots.iter().filter(|slot| slot.item.is_some()).count();
        let summary = self
            .slots
            .iter()
            .filter(|slot| slot.item.is_none() && slot.summary_done)
            .count();
        [self.slots.len(), done, summary, self.retained]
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
        ensure_non_empty(&message)?;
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
                let inner = match name {
                    "error" => value,
                    _ => value.get("response").unwrap_or(value),
                };
                self.out.failure = Some(provider_failure(value, inner));
                Err(Error::new(Error::PROVIDER_ERROR))
            }
            // Streamed before the item that holds it.
            "response.refusal.delta" | "response.refusal.done" => Err(Error::new(PROVIDER_REFUSAL)),
            "response.created" if !started => {
                self.id = Some(id(field(value, "response")?, "id")?.into());
                Ok(())
            }
            _ if !started || name == "response.created" => Err(Error::new("InvalidStream")),
            "response.incomplete" => {
                let reason = self.incomplete(value, field(value, "response")?)?;
                self.incomplete = Some(reason);
                Ok(())
            }
            "response.output_item.added" => self.added(value),
            "response.output_item.done" => self.finished(value),
            "response.output_text.delta" => self.delta(value, "message"),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.delta(value, "reasoning")
            }
            "response.completed" => self.completed(value, field(value, "response")?),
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
            "response.reasoning_summary_text.done" | "response.reasoning_summary_part.done" => {
                if let Ok(index) = super::index(value, "output_index")
                    && let Some(slot) = self.slots.get_mut(index)
                    && slot.kind == "reasoning"
                    && slot.item.is_none()
                {
                    slot.summary_done = true;
                }
                Ok(())
            }
            // Done markers, metadata, and the event types the API adds: the
            // final items in `response.completed` are what counts.
            _ => Ok(()),
        }
    }
    /// Terminal identity/status validation for `response.incomplete`.
    /// Usage that does not parse is dropped, not a failed reply.
    fn incomplete(&mut self, envelope: &Value, response: &Value) -> Result<Option<String>> {
        if self.id.as_deref() != Some(text(response, "id")?) {
            return Err(Error::new("ConflictingResponse"));
        }
        self.count(response);
        if present(response, "error").is_some() {
            self.out.failure = Some(provider_failure(envelope, response));
            return Err(Error::new(Error::PROVIDER_ERROR));
        }
        if json::optional(response, "status")?.is_some_and(|value| value != "incomplete") {
            return Err(Error::new("InvalidStream"));
        }
        Ok(incomplete_reason(response).map(str::to_owned))
    }
    fn added(&mut self, value: &Value) -> Result<()> {
        let item = field(value, "item")?;
        let item_id = id(item, "id")?;
        if super::index(value, "output_index")? != self.slots.len()
            || self.slots.iter().any(|s| s.id == item_id)
        {
            return Err(Error::new("InvalidResponseItem"));
        }

        let kind = item_kind(item)?;
        let named = kind == "function_call"
            && call_name(item).is_some_and(|name| {
                self.out.push_call(name);
                true
            });

        self.slots.push(Slot {
            id: item_id.into(),
            kind: kind.into(),
            item: None,
            named,
            summary_done: false,
        });
        Ok(())
    }
    fn finished(&mut self, value: &Value) -> Result<()> {
        let item = field(value, "item")?;
        // `retained` sums the items' encodings, the measure `state_bytes`
        // holds the provider's final array to.
        let bytes = json::encode(item, REPLAY_LIMIT)?.len();
        if bytes > REPLAY_LIMIT - self.retained {
            return Err(Error::new("ResponseLimit"));
        }
        let mut new_name = None;
        let slot = self.streaming(value, id(item, "id")?)?;
        if slot.kind != item_kind(item)? {
            return Err(Error::new("ConflictingResponse"));
        }
        if slot.kind == "function_call"
            && !slot.named
            && let Some(name) = call_name(item)
        {
            slot.named = true;
            new_name = Some(name);
        }
        slot.item = Some(item.clone());
        self.retained += bytes;
        if let Some(name) = new_name {
            self.out.push_call(name);
        }
        Ok(())
    }
    fn delta(&mut self, value: &Value, kind: &str) -> Result<()> {
        let slot = self.streaming(value, text(value, "item_id")?)?;
        if slot.kind != kind {
            return Err(Error::new("InvalidStream"));
        }
        if kind == "reasoning" {
            slot.summary_done = false;
        }
        let out = match kind {
            "message" => &mut self.out.content,
            _ => &mut self.out.reasoning,
        };
        append(out, text(value, "delta")?, conversation::TEXT_LIMIT)
    }
    fn completed(&mut self, envelope: &Value, response: &Value) -> Result<()> {
        if self.id.as_deref() != Some(text(response, "id")?) {
            return Err(Error::new("ConflictingResponse"));
        }
        self.count(response);
        if present(response, "error").is_some() {
            self.out.failure = Some(provider_failure(envelope, response));
            return Err(Error::new(Error::PROVIDER_ERROR));
        }
        let status = json::optional(response, "status")?.filter(|s| *s != "completed");
        let details = present(response, "incomplete_details");
        if status.is_some() || details.is_some() {
            let reason = incomplete_reason(response).or(status);
            if reason == Some("content_filter") {
                return Err(Error::new(PROVIDER_REFUSAL));
            }
            return Err(incomplete(reason));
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
        let bytes = state_bytes(output).ok_or(Error::new("ResponseLimit"))?;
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
                        if item.get(key) == Some(value) {
                            continue;
                        }
                        let empty_prior = value.is_null()
                            || value.as_str() == Some("")
                            || value.as_array().is_some_and(Vec::is_empty);
                        let status_completed = key == "status"
                            && value.as_str() == Some("in_progress")
                            && item.get(key).and_then(Value::as_str) == Some("completed");
                        let metadata_key = matches!(
                            key.as_str(),
                            "encrypted_content" | "summary" | "annotations" | "logprobs"
                        ) || (kind == "reasoning" && key == "content");
                        if !(status_completed || (empty_prior && metadata_key)) {
                            return Err(Error::new("ConflictingResponse"));
                        }
                    }
                }
                if slot.kind == "function_call"
                    && !slot.named
                    && let Some(name) = call_name(item)
                {
                    slot.named = true;
                    self.out.push_call(name);
                }
                slot.item = Some(item.clone());
            } else {
                let named = kind == "function_call"
                    && call_name(item).is_some_and(|name| {
                        self.out.push_call(name);
                        true
                    });
                self.slots.push(Slot {
                    id: id.into(),
                    kind: kind.into(),
                    item: Some(item.clone()),
                    named,
                    summary_done: false,
                });
            }
        }
        // The output array, by the same measure a streamed item added.
        self.retained = bytes;
        Ok(())
    }

    /// Usage is accounting, not the reply: a partial or mixed usage object
    /// leaves the counts as they were rather than failing a reply.
    fn count(&mut self, response: &Value) {
        let Some(value) = present(response, "usage") else {
            return;
        };
        if let Ok(usage) = Usage::parse(value) {
            self.usage = Some(usage);
        }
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
fn provider_failure(envelope: &Value, inner: &Value) -> crate::diagnostic::Provider {
    let mut provider = crate::diagnostic::Provider::parse(inner);
    if provider.request_id.is_none() {
        provider.request_id = envelope
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    provider
}
fn item_kind(item: &Value) -> Result<&str> {
    let kind = text(item, "type")?;
    if kind.is_empty() {
        return Err(Error::new("InvalidResponseItem"));
    }
    Ok(kind)
}

fn call_name(item: &Value) -> Option<&str> {
    item.get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
}

fn incomplete_reason(response: &Value) -> Option<&str> {
    present(response, "incomplete_details")
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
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
            return Err(Error::new(PROVIDER_REFUSAL));
        }
        append(content, text(part, "text")?, conversation::TEXT_LIMIT)?;
    }
    Ok(())
}
fn assemble(items: &[Value]) -> Result<Assistant> {
    if !bounded(items) {
        return Err(Error::new("ResponseLimit"));
    }
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    let mut ids = HashSet::new();
    for item in items {
        if !ids.insert(id(item, "id")?) {
            return Err(Error::new("DuplicateResponseItem"));
        }
        if let Some(status) = json::optional(item, "status")?.filter(|s| *s != "completed") {
            return Err(incomplete(Some(status)));
        }
        match item_kind(item)? {
            "message" => output_text(item, &mut content)?,
            "function_call" => tool_calls.push(Call {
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
    conversation::validate_calls(&tool_calls)?;
    let message = Assistant {
        tool_calls,
        ..Assistant::text(content)
    };
    let message = super::sealed(message, Replay::new(Wire::OpenaiResponses, items.to_vec()))?;
    // Replay keeps the historical rule, so a recorded whitespace answer still
    // loads: only a reply with no text at all is refused here.
    if message.content.as_deref() == Some("") && message.tool_calls.is_empty() {
        return Err(empty_reply(&message));
    }

    Ok(message)
}
/// The request body without `extra_body`, which the caller merges.
pub(crate) fn request(
    model: &str,
    mut tools: Vec<Value>,
    messages: &[Message],
    urls: &mut Urls,
    max_tokens: Option<u32>,
    effort: Option<Effort>,
) -> Result<Value> {
    // The system message, always first, is the request's `instructions`.
    let (instructions, messages) = match messages {
        [Message::System(text), rest @ ..] => (Some(text.as_str()), rest),
        _ => (None, messages),
    };
    let mut input = Vec::new();
    for message in messages {
        let said = |text: &str| json!({"type":"message","role":"assistant","content":text});
        match message {
            Message::Assistant(reply) => {
                validate_replay(reply)?;
                let state = reply.provider_state.as_ref();
                let output = state.map_or(&[][..], |replay| replay.output.as_slice());
                // The provider's own items, exactly as they came; or the
                // kept reasoning of an edited reply, then the reply itself.
                input.extend(output.iter().cloned());
                if only_reasoning(output) {
                    if let Some(text) = reply.content.as_deref().filter(|c| !c.is_empty()) {
                        input.push(said(text));
                    }
                    for call in &reply.tool_calls {
                        input.push(json!({"type":"function_call","call_id":call.id,"name":call.function.name,"arguments":call.function.arguments}));
                    }
                }
            }
            Message::Checkpoint(text) => {
                if !text.is_empty() {
                    input.push(said(text));
                }
            }
            Message::Tool(tool) => {
                let mut output = json!(tool.content);
                if !tool.files.is_empty() {
                    output = parts(Some(&tool.content), &tool.files, urls, false).into();
                }
                input.push(json!({"type":"function_call_output","call_id":tool.tool_call_id,"output":output}));
            }
            Message::System(_) => return Err(Error::new("InvalidTranscript")),
            Message::User(_) | Message::Note(_) => {
                let mut content = json!(message.content());
                if !message.files().is_empty() {
                    content = parts(message.content(), message.files(), urls, true).into();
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
    // Summaries stream while the model thinks: progress to show.
    match effort.and_then(Effort::wire) {
        Some("none") => request["reasoning"] = json!({"effort": "none"}),
        Some(value) => request["reasoning"] = json!({"effort": value, "summary": "auto"}),
        None => {}
    }
    if let Some(count) = max_tokens {
        request["max_output_tokens"] = count.into();
    }
    Ok(request)
}

/// Content parts: the text, then each file, after its label if `labeled`.
fn parts(text: Option<&str>, files: &[Media], urls: &mut Urls, labeled: bool) -> Vec<Value> {
    media_parts(
        "input_text",
        text.filter(|text| !text.is_empty()),
        files.iter().map(|file| (labeled.then(String::new), file)),
        urls,
        |file, url| match file.kind().pixels() {
            true => json!({"type":"input_image","image_url":url}),
            false => json!({"type":"input_file","filename":file.filename(),"file_data":url}),
        },
    )
}

/// A reply's state is the provider's items, which must say exactly what the
/// message's text and calls say, or after an edit only its reasoning items.
pub(crate) fn validate_replay(message: &Assistant) -> Result<()> {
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
pub(crate) fn summary(replay: &Replay) -> Option<String> {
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
