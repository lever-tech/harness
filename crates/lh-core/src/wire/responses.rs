//! Responses owns its opaque continuation; it is never converted to another wire.
use super::{Decode, Effort, ModelResult, REPLAY_LIMIT, Replaced, Wire, append, bounded};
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
    content: String,
    reasoning: String,
    retained: usize,
    /// Bytes of tool arguments streamed.
    arguments: usize,
    usage: Option<Usage>,
    /// The reply, set by `response.completed`.
    reply: Option<(Message, Replaced)>,
    failure: Option<String>,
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
        Ok(self.reply.is_some())
    }
    fn accounting(&mut self, event: sse::Event) -> Result<bool> {
        let value = json::value(&event.data)?;
        let name = text(&value, "type")?;
        if !matches!(event.name.as_str(), "" | "message") && event.name != name {
            return Err(Error::new("InvalidStream"));
        }
        match name {
            "error" => Err(Error::new("ProviderError")),
            "response.created" if self.id.is_none() => {
                self.id = Some(id(field(&value, "response")?, "id")?.into());
                Ok(false)
            }
            _ if self.id.is_none() || name == "response.created" => {
                Err(Error::new("InvalidStream"))
            }
            "response.completed" | "response.incomplete" | "response.failed" => {
                let response = field(&value, "response")?;
                if self.id.as_deref() != Some(text(response, "id")?) {
                    return Err(Error::new("ConflictingResponse"));
                }
                self.count(response)?;
                if name == "response.failed" || present(response, "error").is_some() {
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
                Ok(true)
            }
            _ => Ok(false),
        }
    }
    fn terminal(&self) -> bool {
        self.reply.is_some()
    }
    fn usage(&self) -> Result<Option<Usage>> {
        Ok(self.usage)
    }
    /// The reasoning is a display-only summary: the item itself stays in the
    /// opaque replay.
    fn shown(&self) -> (&str, &str) {
        (&self.content, &self.reasoning)
    }
    fn streamed(&self) -> (usize, usize) {
        (self.content.len() + self.arguments, self.reasoning.len())
    }
    fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
    fn result(&self) -> Result<ModelResult> {
        // Without `response.completed` no terminal event was seen. Transient,
        // unlike a semantically incomplete response, so a retry before any
        // output is safe.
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
                self.failure = error["message"].as_str().map(Into::into);
                Err(Error::new("ProviderError"))
            }
            "response.incomplete" => {
                self.count(field(value, "response")?)?;
                Err(Error::new("IncompleteResponse"))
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
            "response.output_item.added" => self.added(value),
            "response.output_item.done" => self.finished(value),
            "response.output_text.delta" => self.delta(value, "message"),
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.delta(value, "reasoning")
            }
            "response.completed" => self.completed(field(value, "response")?),
            // Parts are shown apart, as `summary` joins them on replay.
            "response.reasoning_summary_part.added" if !self.reasoning.is_empty() => {
                append(&mut self.reasoning, "\n\n", conversation::TEXT_LIMIT)
            }
            // Counted only to time the stream: the final item is what runs.
            "response.function_call_arguments.delta" => {
                self.arguments += value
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
    /// Streamed text of a `message` or `reasoning` item.
    fn delta(&mut self, value: &Value, kind: &str) -> Result<()> {
        if self.streaming(value, text(value, "item_id")?)?.kind != kind {
            return Err(Error::new("InvalidStream"));
        }
        let out = match kind {
            "message" => &mut self.content,
            _ => &mut self.reasoning,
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
        let (items, replaced) = self.items()?;
        let message = assemble(&items)?;
        let content = message.content.as_deref().unwrap_or("");
        if !self.content.is_empty() && self.content != content {
            return Err(Error::new("ConflictingResponse"));
        }
        self.content = content.into();
        self.reply = Some((message, replaced));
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
    use super::*;
    use crate::wire::feed;
    fn tool() -> Vec<Value> {
        vec![conversation::shell_schema(
            include_str!("../../../lh-config/src/prompts/shell.md"),
            60,
            &[],
        )]
    }
    #[test]
    fn reasoning_effort_is_encoded_and_default_is_omitted() {
        let message = Message::text(Role::User, "hi".into());
        let body = request(
            "m",
            tool(),
            std::slice::from_ref(&message),
            &mut Urls::default(),
            None,
            Some(Effort::High),
        )
        .unwrap();
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        let body = request(
            "m",
            tool(),
            std::slice::from_ref(&message),
            &mut Urls::default(),
            None,
            Some(Effort::Disabled),
        )
        .unwrap();
        assert_eq!(body["reasoning"], json!({"effort": "none"}));
        let body = request(
            "m",
            tool(),
            &[message],
            &mut Urls::default(),
            None,
            Some(Effort::Default),
        )
        .unwrap();
        assert!(body.get("reasoning").is_none());
    }
    #[test]
    fn the_system_message_is_the_instructions_and_nothing_else_is_added() {
        let messages = [
            Message::text(Role::System, "be brief".into()),
            Message::text(Role::User, "hi".into()),
        ];
        let body = request("m", tool(), &messages, &mut Urls::default(), None, None).unwrap();
        assert_eq!(body["instructions"], "be brief");
        assert_eq!(
            body["input"],
            json!([{"type":"message","role":"user","content":"hi"}])
        );
    }
    #[test]
    fn files_go_in_the_call_output_and_the_user_content() {
        let file = |sha: char| Media {
            kind: crate::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: sha.to_string().repeat(64),
            name: None,
        };
        let mut urls = Urls::default();
        urls.insert(file('a').sha256, "data:a".into());
        urls.insert(file('b').sha256, "data:b".into());
        let mut user = Message::text(Role::User, String::new());
        user.files = vec![Media {
            name: Some("x.png".into()),
            ..file('a')
        }];
        let mut call = Message::text(Role::Assistant, String::new());
        call.tool_calls = vec![Call::shell("c1".into(), "{}".into())];
        let result = conversation::ToolResult::new(conversation::Status::Exited);
        let mut viewed = Message::tool("c1".into(), result, "exit 0".into());
        viewed.files = vec![file('b')];
        let mut document = Message::text(Role::User, String::new());
        document.files = vec![Media {
            kind: crate::media::Kind::Pdf,
            width: 0,
            height: 0,
            name: Some("x.pdf".into()),
            ..file('c')
        }];
        urls.insert(file('c').sha256, "data:c".into());
        let messages = [user, call, viewed, document];
        let body = request("m", tool(), &messages, &mut urls, None, None).unwrap();
        // A document goes as a file, under the user's name for it.
        assert_eq!(
            body["input"][3]["content"],
            json!([
                {"type":"input_text","text":"x.pdf, application/pdf, 10 bytes"},
                {"type":"input_file","filename":"x.pdf","file_data":"data:c"}
            ])
        );
        let text = |text: &str| json!({"type":"input_text","text":text});
        let image = |url: &str| json!({"type":"input_image","image_url":url});
        assert_eq!(
            body["input"][0]["content"],
            json!([text("x.png, image/png 1x1, 10 bytes"), image("data:a")])
        );
        assert_eq!(
            body["input"][2]["output"],
            json!([text("exit 0"), image("data:b")])
        );
        assert_eq!(body["parallel_tool_calls"], true);
    }
    fn stream() -> String {
        let item = json!({"id":"m","type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}],"status":"completed"});
        [
            json!({"type":"response.created","response":{"id":"r"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"r"}}),
        ]
        .iter()
        .map(|v| format!("data: {v}\n\n"))
        .collect()
    }
    #[test]
    fn compact_terminal_replay_and_splits() {
        let stream = stream();
        for width in [1, 2, 7, stream.len()] {
            let mut d = Decoder::default();
            feed(&mut d, stream.as_bytes(), width).unwrap();
            let result = d.result().unwrap();
            assert_eq!(result.message.content.as_deref(), Some("hello"));
            assert!(
                request(
                    "test",
                    tool(),
                    &[result.message],
                    &mut Urls::default(),
                    None,
                    None
                )
                .is_ok()
            );
        }
        let trailing = stream + "oops";
        assert!(feed(&mut Decoder::default(), trailing.as_bytes(), 64).is_err());
    }
    #[test]
    fn reasoning_summary_deltas_are_streamed_but_not_replayed() {
        let message = json!({"id":"m","type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}],"status":"completed"});
        let reasoning = json!({"id":"r","type":"reasoning","summary":[{"type":"summary_text","text":"why not"}],"status":"completed"});
        let values = vec![
            json!({"type":"response.created","response":{"id":"resp"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"r","type":"reasoning","summary":[]}}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"r","output_index":0,"summary_index":0,"delta":"why "}),
            json!({"type":"response.reasoning_summary_text.delta","item_id":"r","output_index":0,"summary_index":0,"delta":"not"}),
            json!({"type":"response.reasoning_summary_text.done","item_id":"r","output_index":0,"summary_index":0,"text":"why not"}),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
            json!({"type":"response.output_item.added","output_index":1,"item":{"id":"m","type":"message","role":"assistant","content":[],"status":"in_progress"}}),
            json!({"type":"response.output_text.delta","item_id":"m","output_index":1,"delta":"hello"}),
            json!({"type":"response.output_text.done","item_id":"m","output_index":1,"text":"hello"}),
            // An event type the API added since is passed over.
            json!({"type":"response.future_event","item_id":"m"}),
            json!({"type":"response.output_item.done","output_index":1,"item":message}),
            json!({"type":"response.completed","response":{"id":"resp","output":[reasoning,message]}}),
        ];
        let stream: String = values.iter().map(|v| format!("data: {v}\n\n")).collect();
        let mut d = Decoder::default();
        feed(&mut d, stream.as_bytes(), 64).unwrap();
        let mut result = d.result().unwrap();
        assert_eq!(d.shown().1, "why not");
        assert_eq!(result.message.content.as_deref(), Some("hello"));
        // Recorded as the model that wrote it, which alone reads it back.
        let state = result.message.provider_state.as_mut().unwrap();
        state.model = "test".into();
        let state = state.clone();
        assert_eq!(summary(&state).as_deref(), Some("why not"));
        let body = request(
            "test",
            tool(),
            std::slice::from_ref(&result.message),
            &mut Urls::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(body["input"], json!([reasoning, message]));

        // An edited reply keeps its reasoning items; the rest follows the edit.
        let mut edited_reply = result.message;
        edited_reply.content = Some("hi".into());
        edited_reply.tool_calls = vec![Call::shell("c".into(), r#"{"command":"pwd"}"#.into())];
        assert!(
            request(
                "test",
                tool(),
                std::slice::from_ref(&edited_reply),
                &mut Urls::default(),
                None,
                None
            )
            .is_err()
        );
        edited_reply.provider_state = Wire::OpenaiResponses.edited(&state);
        let body = request(
            "test",
            tool(),
            std::slice::from_ref(&edited_reply),
            &mut Urls::default(),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            body["input"],
            json!([reasoning,
                {"type":"message","role":"assistant","content":"hi"},
                {"type":"function_call","call_id":"c","name":"shell","arguments":r#"{"command":"pwd"}"#}])
        );
        // Hidden reasoning is still reasoning; a reply without any has none.
        let hidden = json!({"id":"r","type":"reasoning","summary":[],"encrypted_content":"x"});
        let replay = |output| Replay::new(Wire::OpenaiResponses, output);
        assert_eq!(summary(&replay(vec![hidden])).as_deref(), Some(""));
        assert_eq!(summary(&replay(vec![message.clone()])), None);
        assert!(
            Wire::OpenaiResponses
                .edited(&replay(vec![message]))
                .is_none()
        );
        edited_reply.provider_state = None;
        assert!(
            request(
                "test",
                tool(),
                &[edited_reply],
                &mut Urls::default(),
                None,
                None
            )
            .is_ok()
        );
    }
    #[test]
    fn summary_parts_stream_apart_as_they_replay() {
        let part = |n: usize| json!({"type":"response.reasoning_summary_part.added","item_id":"r","output_index":0,"summary_index":n,"part":{"type":"summary_text","text":""}});
        let delta = |n: usize, text: &str| json!({"type":"response.reasoning_summary_text.delta","item_id":"r","output_index":0,"summary_index":n,"delta":text});
        let reasoning = json!({"id":"r","type":"reasoning","summary":[{"type":"summary_text","text":"one"},{"type":"summary_text","text":"two"}]});
        let values = [
            json!({"type":"response.created","response":{"id":"resp"}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":"r","type":"reasoning","summary":[]}}),
            part(0),
            delta(0, "one"),
            part(1),
            delta(1, "two"),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        ];
        let stream: String = values.iter().map(|v| format!("data: {v}\n\n")).collect();
        let mut d = Decoder::default();
        feed(&mut d, stream.as_bytes(), 64).unwrap();
        let replay = Replay::new(Wire::OpenaiResponses, vec![reasoning]);
        assert_eq!(d.shown().1, summary(&replay).unwrap());
    }
    #[test]
    fn a_cut_refusal_and_empty_reply_each_carry_their_own_name() {
        let reply = |stream: &str| -> Result<ModelResult> {
            let mut d = Decoder::default();
            feed(&mut d, stream.as_bytes(), 64)?;
            d.result()
        };
        let events = |values: Vec<Value>| {
            values
                .iter()
                .map(|v| format!("data: {v}\n\n"))
                .collect::<String>()
        };
        let created = json!({"type":"response.created","response":{"id":"r"}});
        let item = |status: &str, content: Value| json!({"id":"m","type":"message","role":"assistant","status":status,"content":content});
        let complete = |status: &str, content: Value| {
            events(vec![
                created.clone(),
                json!({"type":"response.output_item.added","output_index":0,"item":item(status, content.clone())}),
                json!({"type":"response.output_item.done","output_index":0,"item":item(status, content)}),
                json!({"type":"response.completed","response":{"id":"r"}}),
            ])
        };
        // A cut stream names the provider's own end, and is final.
        assert_eq!(
            reply(&events(vec![
                created.clone(),
                json!({"type":"response.incomplete","response":{"id":"r"}}),
            ]))
            .unwrap_err()
            .name(),
            "IncompleteResponse"
        );
        assert_eq!(
            reply(&complete("in_progress", json!([])))
                .unwrap_err()
                .name(),
            "IncompleteResponse"
        );
        // A refusal is final too, streamed or not.
        assert_eq!(
            reply(&events(vec![
                created.clone(),
                json!({"type":"response.refusal.delta","item_id":"m","output_index":0,"content_index":0,"delta":"no"}),
            ]))
            .unwrap_err()
            .name(),
            "ProviderRefusal"
        );
        let refusal = json!([{"type":"refusal","refusal":"no"}]);
        assert_eq!(
            reply(&complete("completed", refusal)).unwrap_err().name(),
            "ProviderRefusal"
        );
        // A completed reply with nothing to send was dropped, and is retried.
        assert_eq!(
            reply(&complete("completed", json!([]))).unwrap_err().name(),
            "EmptyResponse"
        );
        assert_eq!(
            reply(&events(vec![
                created.clone(),
                json!({"type":"response.completed","response":{"id":"r","output":[]}}),
            ]))
            .unwrap_err()
            .name(),
            "EmptyResponse"
        );
        assert_eq!(
            reply(&complete(
                "completed",
                json!([{"type":"output_text","text":" \n"}])
            ))
            .unwrap_err()
            .name(),
            "EmptyResponse"
        );
        // A call ID the harness cannot send back is a dropped reply as well.
        let call = json!({"id":"i","type":"function_call","call_id":"","name":"shell","arguments":"{}","status":"completed"});
        assert_eq!(
            reply(&events(vec![
                created.clone(),
                json!({"type":"response.output_item.added","output_index":0,"item":call.clone()}),
                json!({"type":"response.output_item.done","output_index":0,"item":call}),
                json!({"type":"response.completed","response":{"id":"r"}}),
            ]))
            .unwrap_err()
            .name(),
            "InvalidToolCall"
        );
    }
    #[test]
    fn incomplete_or_modified_replay_is_rejected() {
        let mut d = Decoder::default();
        feed(&mut d, stream().as_bytes(), 64).unwrap();
        let mut message = d.result().unwrap().message;
        message.content = Some("different".into());
        assert!(request("test", tool(), &[message], &mut Urls::default(), None, None).is_err());
        let mut d = Decoder::default();
        assert!(
            feed(
                &mut d,
                b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\"}}\n\n",
                64
            )
            .is_err()
        );
    }
}
