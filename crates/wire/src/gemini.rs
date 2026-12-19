//! Google Gemini Interactions API (`POST /v1/interactions`, stateless `store: false`).
//! A reply's steps (`thought`, `model_output`, `function_call`) are its replay
//! state: signed `thought` steps go back verbatim only while the prefix before
//! them is unchanged.
use super::{
    Decode, Effort, ModelResult, Prefix, REPLAY_LIMIT, Replaced, Request, Streamed, Target, Wire,
    append, bounded, ensure_non_empty, incomplete, media_parts,
};
use crate::{
    conversation::{self, Assistant, Call, CallKind, Function, Message, Replay},
    digest::Digest,
    error::{Error, Fact, Result},
    json::{self, field, present, text},
    media::{Media, Urls},
    sse,
    usage::Usage,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// A step opened during SSE streaming, tracked by `index`.
struct Slot {
    kind: String,
    step: Value,
    /// Whether this `thought` step has already streamed visible summary text.
    summarized: bool,
}

#[derive(Default)]
pub struct Decoder {
    started: bool,
    slots: Vec<Slot>,
    open: Option<usize>,
    /// Accumulated JSON argument string for the open `function_call` step.
    args: String,
    /// Whether streamed arguments passed `ARGUMENT_LIMIT`.
    args_long: bool,
    out: Streamed,
    retained: usize,
    usage: Option<Usage>,
    /// Terminal interaction status from `interaction.completed`.
    status: Option<String>,
    done: bool,
    replaced: Replaced,
}

impl Decode for Decoder {
    const LIMIT: usize = REPLAY_LIMIT;

    fn event(&mut self, event: sse::Event) -> Result<bool> {
        if event.data == b"[DONE]" {
            if self.status.is_none() {
                return Err(Error::new("IncompleteStream"));
            }
            self.done = true;
            return Ok(true);
        }

        let value = json::value(&event.data)?;
        let root = value
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(&value);
        if event.name == "error"
            || root.get("event_type").and_then(Value::as_str) == Some("error")
            || present(root, "error").is_some()
        {
            self.out.failure = Some(crate::diagnostic::Provider::parse(&value));
            return Err(Error::new(Error::PROVIDER_ERROR));
        }

        let name = text(&value, "event_type")?;
        if !matches!(event.name.as_str(), "" | "message") && event.name != name {
            return Err(Error::new("InvalidStream"));
        }

        self.event_inner(&value, name)?;
        Ok(self.done)
    }

    fn terminal(&self) -> bool {
        self.status.is_some()
    }

    fn rejection(&self) -> Option<Error> {
        match self.status.as_deref() {
            None | Some("completed" | "requires_action") => None,
            Some("failed") => Some(Error::new(Error::PROVIDER_ERROR)),
            Some("cancelled") => Some(
                Error::new(Error::PROVIDER_ERROR)
                    .with(Fact::Reason("provider cancelled interaction".into())),
            ),
            Some(reason) => Some(incomplete(Some(reason))),
        }
    }

    fn usage(&self) -> Result<Option<Usage>> {
        Ok(self.usage)
    }

    fn out(&self) -> &Streamed {
        &self.out
    }

    fn state(&self) -> [usize; 4] {
        [
            self.slots.len(),
            usize::from(self.open.is_some()),
            usize::from(self.status.is_some()),
            self.retained,
        ]
    }

    fn result(&self) -> Result<ModelResult> {
        if let Some(error) = self.rejection() {
            return Err(error);
        }
        if self.status.is_none() {
            return Err(Error::new("IncompleteStream"));
        }
        let steps: Vec<Value> = self
            .slots
            .iter()
            .filter(|slot| is_replayable(&slot.step))
            .map(|slot| slot.step.clone())
            .collect();
        let message = assemble(&steps)?;
        Ok(ModelResult {
            message,
            usage: self.usage,
            speed: Default::default(),
            replaced: self.replaced.clone(),
        })
    }
}

impl Decoder {
    fn event_inner(&mut self, value: &Value, name: &str) -> Result<()> {
        let known = matches!(
            name,
            "interaction.status_update"
                | "step.start"
                | "step.delta"
                | "step.stop"
                | "interaction.completed"
        );
        match name {
            "interaction.created" if !self.started => {
                self.started = true;
                self.count(value.get("interaction").and_then(|i| i.get("usage")));
                Ok(())
            }
            "interaction.created" => Err(Error::new("InvalidStream")),
            _ if !known => {
                if self.status.is_some() {
                    return Err(Error::new("InvalidStream"));
                }
                Ok(())
            }
            _ if !self.started || self.status.is_some() => Err(Error::new("InvalidStream")),
            "interaction.status_update" => {
                self.count(value.get("usage"));
                Ok(())
            }
            "step.start" => self.step_start(value),
            "step.delta" => self.step_delta(value),
            "step.stop" => self.step_stop(value),
            "interaction.completed" => self.completed(value),
            _ => unreachable!("matched known events"),
        }
    }

    fn step_start(&mut self, value: &Value) -> Result<()> {
        let index = super::index(value, "index")?;
        if self.open.is_some() || index != self.slots.len() {
            return Err(Error::new("InvalidStream"));
        }
        let step = field(value, "step")?;
        let kind = text(step, "type")?;
        if kind.is_empty() {
            return Err(Error::new("InvalidResponseItem"));
        }

        let initial = match kind {
            "thought" => json!({"type": "thought"}),
            "model_output" => json!({"type": "model_output", "content": []}),
            "function_call" => {
                let id = text(step, "id")?;
                let name = text(step, "name")?;
                self.args.clear();
                self.args_long = false;
                let arguments = step
                    .get("arguments")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                self.retain(id.len() + name.len())?;
                self.out.push_call(name);
                json!({"type": "function_call", "id": id, "name": name, "arguments": arguments})
            }
            _ => json!({"type": kind}),
        };

        self.slots.push(Slot {
            kind: kind.into(),
            step: initial,
            summarized: false,
        });
        self.open = Some(index);

        // Defensively absorb any initial content/summary/signature carried in `step.start`.
        match kind {
            "thought" => {
                if let Some(sig) = step.get("signature").and_then(Value::as_str) {
                    self.add_signature(index, sig)?;
                }
                if let Some(summary) = step.get("summary").and_then(Value::as_array) {
                    for part in summary {
                        if let Some(piece) = part.get("text").and_then(Value::as_str) {
                            self.add_thought_summary(index, piece)?;
                        }
                    }
                }
            }
            "model_output" => {
                if let Some(content) = step.get("content").and_then(Value::as_array) {
                    for part in content {
                        if part.get("type").and_then(Value::as_str) == Some("text")
                            && let Some(piece) = part.get("text").and_then(Value::as_str)
                        {
                            self.add_text(index, piece)?;
                        }
                    }
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn step_delta(&mut self, value: &Value) -> Result<()> {
        let index = super::index(value, "index")?;
        if self.open != Some(index) {
            return Err(Error::new("InvalidStream"));
        }
        let delta = field(value, "delta")?;
        let delta_kind = text(delta, "type")?;
        let step_kind = self.slots[index].kind.as_str();

        match (delta_kind, step_kind) {
            ("text", "model_output") => self.add_text(index, text(delta, "text")?),
            ("thought_summary", "thought") => {
                let content = field(delta, "content")?;
                if let Some(items) = content.as_array() {
                    for item in items {
                        if let Some(piece) = item.get("text").and_then(Value::as_str) {
                            self.add_thought_summary(index, piece)?;
                        }
                    }
                } else if let Some(piece) = content.get("text").and_then(Value::as_str) {
                    self.add_thought_summary(index, piece)?;
                }
                Ok(())
            }
            ("thought_signature", "thought") => {
                self.add_signature(index, text(delta, "signature")?)
            }
            ("arguments_delta", "function_call") => {
                let piece = text(delta, "arguments")?;
                self.out.arguments += piece.len();
                self.args_long |=
                    append(&mut self.args, piece, conversation::ARGUMENT_LIMIT).is_err();
                Ok(())
            }
            ("text" | "thought_summary" | "thought_signature" | "arguments_delta", _) => {
                Err(Error::new("UnsupportedResponseEvent"))
            }
            // Unknown delta types (or future extensions) are ignored cleanly.
            _ => Ok(()),
        }
    }

    fn step_stop(&mut self, value: &Value) -> Result<()> {
        let index = super::index(value, "index")?;
        if self.open != Some(index) {
            return Err(Error::new("InvalidStream"));
        }
        self.open = None;
        self.count(value.get("usage"));

        if self.slots[index].kind != "function_call" {
            return Ok(());
        }

        let streamed = !self.args.is_empty() || self.args_long;
        if streamed {
            let mut raw = std::mem::take(&mut self.args);
            let long = std::mem::take(&mut self.args_long);
            if let Some(why) = conversation::repair(&mut raw, long) {
                let id = self.slots[index].step["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                self.replaced.push((id, why));
            }
            let parsed = json::strict(raw.as_bytes()).map_err(|_| Error::new("InvalidToolCall"))?;
            self.slots[index].step["arguments"] = parsed;
        }

        let bytes = json::encode(&self.slots[index].step["arguments"], REPLAY_LIMIT)
            .map_err(|_| Error::new("ResponseLimit"))?
            .len();
        self.retain(bytes)?;
        Ok(())
    }

    fn completed(&mut self, value: &Value) -> Result<()> {
        if self.open.is_some() {
            return Err(Error::new("InvalidStream"));
        }
        let interaction = field(value, "interaction")?;
        self.count(interaction.get("usage"));
        if present(interaction, "error").is_some() {
            self.out.failure = Some(crate::diagnostic::Provider::parse(interaction));
            return Err(Error::new(Error::PROVIDER_ERROR));
        }
        let status = text(interaction, "status")?;
        if status.is_empty() {
            return Err(incomplete(None));
        }
        self.status = Some(status.into());
        Ok(())
    }

    fn retain(&mut self, bytes: usize) -> Result<()> {
        if bytes > REPLAY_LIMIT - self.retained {
            return Err(Error::new("ResponseLimit"));
        }
        self.retained += bytes;
        Ok(())
    }

    fn add_text(&mut self, index: usize, piece: &str) -> Result<()> {
        self.retain(piece.len())?;
        append(&mut self.out.content, piece, conversation::TEXT_LIMIT)?;
        let content = self.slots[index].step["content"]
            .as_array_mut()
            .expect("model_output content array");
        if let Some(Value::String(text)) = content.last_mut().and_then(|part| part.get_mut("text"))
        {
            text.push_str(piece);
        } else {
            content.push(json!({"type": "text", "text": piece}));
        }
        Ok(())
    }

    fn add_thought_summary(&mut self, index: usize, piece: &str) -> Result<()> {
        if piece.is_empty() {
            return Ok(());
        }
        self.retain(piece.len())?;
        if !self.slots[index].summarized && !self.out.reasoning.is_empty() {
            append(&mut self.out.reasoning, "\n\n", conversation::TEXT_LIMIT)?;
        }
        self.slots[index].summarized = true;
        append(&mut self.out.reasoning, piece, conversation::TEXT_LIMIT)?;

        let step = &mut self.slots[index].step;
        if !step["summary"].is_array() {
            step["summary"] = json!([]);
        }
        let summary = step["summary"].as_array_mut().expect("summary array");
        if let Some(Value::String(text)) = summary.last_mut().and_then(|part| part.get_mut("text"))
        {
            text.push_str(piece);
        } else {
            summary.push(json!({"type": "text", "text": piece}));
        }
        Ok(())
    }

    fn add_signature(&mut self, index: usize, signature: &str) -> Result<()> {
        if signature.is_empty() {
            return Ok(());
        }
        self.retain(signature.len())?;
        let step = &mut self.slots[index].step;
        match &mut step["signature"] {
            Value::String(existing) => existing.push_str(signature),
            _ => step["signature"] = signature.into(),
        }
        Ok(())
    }

    fn count(&mut self, usage: Option<&Value>) {
        if let Some(usage) = usage.and_then(Usage::from_gemini_interactions) {
            self.usage = Some(usage);
        }
    }
}

fn is_thought(step: &Value) -> bool {
    step["type"].as_str() == Some("thought")
}

fn is_replayable(step: &Value) -> bool {
    match step["type"].as_str() {
        Some("thought") => {
            step.get("signature")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || step
                    .get("summary")
                    .and_then(Value::as_array)
                    .is_some_and(|items| !items.is_empty())
        }
        Some("model_output" | "function_call") => true,
        _ => false,
    }
}

fn whole_thought(step: &Value) -> bool {
    if !is_thought(step) {
        return false;
    }
    let sig_ok = step.get("signature").is_none_or(Value::is_string);
    let summary_ok = step.get("summary").is_none_or(|v| {
        v.as_array()
            .is_some_and(|items| items.iter().all(|part| part["text"].is_string()))
    });
    sig_ok && summary_ok && is_replayable(step)
}

fn assemble(steps: &[Value]) -> Result<Assistant> {
    if !bounded(steps) {
        return Err(Error::new("ResponseLimit"));
    }
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    for step in steps {
        match text(step, "type")? {
            "thought" if whole_thought(step) => {}
            "thought" => return Err(Error::new("InvalidResponse")),
            "model_output" => {
                let parts = field(step, "content")?
                    .as_array()
                    .ok_or(Error::new("InvalidResponse"))?;
                for part in parts {
                    if part.get("type").and_then(Value::as_str) == Some("text") {
                        append(&mut content, text(part, "text")?, conversation::TEXT_LIMIT)?;
                    }
                }
            }
            "function_call" => {
                let arguments = field(step, "arguments")?;
                let id = text(step, "id")?;
                if !arguments.is_object() || !crate::text::valid(id, 256) {
                    return Err(Error::new("InvalidToolCall"));
                }
                tool_calls.push(Call {
                    id: id.into(),
                    kind: CallKind::Function,
                    function: Function {
                        name: text(step, "name")?.into(),
                        arguments: arguments.to_string(),
                    },
                });
            }
            _ => return Err(Error::new("UnsupportedResponseItem")),
        }
    }
    conversation::validate_calls(&tool_calls)?;
    let message = Assistant {
        tool_calls,
        ..Assistant::text(content)
    };
    let message = super::sealed(
        message,
        Replay::new(Wire::GeminiInteractions, steps.to_vec()),
    )?;
    // Named for what it did: only its thoughts came back.
    ensure_non_empty(&message)?;

    Ok(message)
}

/// Encodes a stateless Interactions API request (`store: false`, `stream: true`)
/// and computes its replay `Prefix` hash.
pub(crate) fn request(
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
        ..
    } = to;

    let (system, messages) = match messages {
        [Message::System(text), rest @ ..] => (text.as_str(), rest),
        _ => ("", messages),
    };

    let tools: Vec<_> = tools
        .into_iter()
        .map(|mut tool| {
            if let Some(obj) = tool.as_object_mut() {
                obj.insert("type".into(), "function".into());
            }
            tool
        })
        .collect();
    let tools = Value::from(tools);

    let mut prefix = Prefix::new(&tools, digest);
    prefix.add(&system.into());

    let mut steps = Vec::new();
    let mut unsent = 0;
    let mut call_names: BTreeMap<String, String> = BTreeMap::new();

    for message in messages {
        match message {
            Message::System(_) => return Err(Error::new("InvalidTranscript")),
            Message::User(_) | Message::Note(_) => {
                let mut content = content_parts(message.content(), message.files(), urls, true);
                if content.is_empty() {
                    content.push(json!({"type": "text", "text": ""}));
                }
                let step = json!({"type": "user_input", "content": content});
                prefix.add(&step);
                steps.push(step);
            }
            Message::Assistant(reply) => {
                validate_replay(reply)?;
                for call in &reply.tool_calls {
                    call_names.insert(call.id.clone(), call.function.name.clone());
                }
                for step in assistant(reply, &prefix, &mut unsent)? {
                    prefix.add(&step);
                    steps.push(step);
                }
            }
            Message::Checkpoint(text) => {
                if !text.is_empty() {
                    let step = said(text);
                    prefix.add(&step);
                    steps.push(step);
                }
            }
            Message::Tool(tool) => {
                let id = tool.tool_call_id.as_str();
                let name = call_names.get(id).map(String::as_str).unwrap_or("tool");
                let mut result = content_parts(Some(&tool.content), &tool.files, urls, false);
                if result.is_empty() {
                    result.push(json!({"type": "text", "text": ""}));
                }
                let step = json!({
                    "type": "function_result",
                    "call_id": id,
                    "name": name,
                    "result": result,
                });
                prefix.add(&step);
                steps.push(step);
            }
        }
    }

    let mut config = serde_json::Map::new();
    if effort != Some(Effort::Disabled) {
        config.insert("thinking_summaries".into(), "auto".into());
        if let Some(level) = effort.and_then(Effort::wire) {
            config.insert("thinking_level".into(), level.into());
        }
    } else {
        config.insert("thinking_summaries".into(), "none".into());
    }
    if let Some(count) = max_tokens {
        config.insert("max_output_tokens".into(), count.into());
    }

    let mut body = json!({
        "model": model,
        "input": steps,
        "store": false,
        "stream": true,
        "tools": tools,
        "generation_config": config,
    });
    if !system.is_empty() {
        body["system_instruction"] = system.into();
    }

    Ok(Request {
        body,
        prefix: Some(prefix.hash()),
        unsent,
    })
}

/// The step that says `text` as the model's.
fn said(text: &str) -> Value {
    json!({
        "type": "model_output",
        "content": [{"type": "text", "text": text}],
    })
}
fn assistant(message: &Assistant, prefix: &Prefix, unsent: &mut usize) -> Result<Vec<Value>> {
    let state = message.provider_state.as_ref();
    let holds = state.is_some_and(|replay| prefix.holds(replay));
    let thought = state.is_some_and(|replay| replay.output.iter().any(is_thought));
    if thought && !holds && state.is_some_and(|replay| replay.prefix.is_some()) {
        *unsent += 1;
    }

    let output = state.map_or(&[][..], |replay| replay.output.as_slice());
    let mut steps: Vec<Value> = output
        .iter()
        .filter(|step| holds || !is_thought(step))
        .filter(|step| {
            step["type"] != "model_output"
                || step["content"]
                    .as_array()
                    .is_some_and(|parts| !parts.is_empty())
        })
        .cloned()
        .collect();

    if only_thought(output) {
        if let Some(text) = message.content.as_deref().filter(|c| !c.is_empty()) {
            steps.push(said(text));
        }
        for call in &message.tool_calls {
            let arguments = json::strict(call.function.arguments.as_bytes())
                .map_err(|_| Error::new("InvalidToolCall"))?;
            steps.push(json!({
                "type": "function_call",
                "id": call.id,
                "name": call.function.name,
                "arguments": arguments,
            }));
        }
    }

    Ok(steps)
}

fn content_parts(
    text: Option<&str>,
    files: &[Media],
    urls: &mut Urls,
    labeled: bool,
) -> Vec<Value> {
    media_parts(
        "text",
        text.filter(|text| !text.is_empty()),
        files.iter().map(|file| (labeled.then(String::new), file)),
        urls,
        |file, url| {
            let data = url.split_once(";base64,").map_or(url, |(_, data)| data);
            let kind = if file.kind().pixels() {
                "image"
            } else {
                "document"
            };
            json!({
                "type": kind,
                "mime_type": file.kind().mime(),
                "data": data,
            })
        },
    )
}

pub(crate) fn validate_replay(message: &Assistant) -> Result<()> {
    let edit = |steps: &[Value]| only_thought(steps).then(|| steps.iter().all(whole_thought));
    super::replays(message, edit, assemble)
}

fn only_thought(steps: &[Value]) -> bool {
    steps.iter().all(is_thought)
}

/// Readable thought summaries from a Gemini Interactions reply: `None` without
/// `thought` steps, `Some("")` when only an opaque `signature` was returned.
pub(crate) fn summary(replay: &Replay) -> Option<String> {
    let thoughts = replay.output.iter().filter(|step| is_thought(step));
    let mut found = false;
    let mut parts = Vec::new();
    for step in thoughts {
        found = true;
        let text: String = step["summary"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["text"].as_str())
            .collect();
        if !text.is_empty() {
            parts.push(text);
        }
    }
    found.then(|| parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversation::{Status, ToolMessage, ToolResult};

    fn events(values: &[Value], done: bool) -> String {
        let mut out = String::new();
        for value in values {
            if let Some(kind) = value.get("event_type").and_then(Value::as_str) {
                out.push_str(&format!("event: {kind}\n"));
            }
            out.push_str(&format!("data: {value}\n\n"));
        }
        if done {
            out.push_str("event: done\ndata: [DONE]\n\n");
        }
        out
    }

    fn decoded(values: &[Value], done: bool) -> Result<ModelResult> {
        let raw = events(values, done);
        let mut decoder = Decoder::default();
        super::super::feed(&mut decoder, raw.as_bytes(), 17)?;
        decoder.result()
    }

    #[test]
    fn decodes_live_style_thought_signature_tool_call_and_usage() {
        let stream = [
            json!({"event_type": "interaction.created", "interaction": {"object": "interaction", "model": "gemini-4-neon"}}),
            json!({"event_type": "interaction.status_update", "status": "in_progress"}),
            json!({"event_type": "step.start", "index": 0, "step": {"type": "thought"}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_summary", "content": {"type": "text", "text": "Plan: "}}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_summary", "content": {"type": "text", "text": "run ls"}}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_signature", "signature": "sig_abc"}}),
            json!({"event_type": "step.stop", "index": 0}),
            json!({"event_type": "step.start", "index": 1, "step": {"type": "function_call", "id": "call_1", "name": "shell", "arguments": {}}}),
            json!({"event_type": "step.delta", "index": 1, "delta": {"type": "arguments_delta", "arguments": "{\"command\":\"ls\"}"}}),
            json!({"event_type": "step.stop", "index": 1}),
            json!({"event_type": "interaction.completed", "interaction": {
                "status": "requires_action",
                "usage": {
                    "total_input_tokens": 152,
                    "total_cached_tokens": 40,
                    "total_output_tokens": 628,
                    "total_thought_tokens": 1269,
                    "total_tokens": 2049
                }
            }}),
        ];

        let reply = decoded(&stream, true).unwrap();
        assert_eq!(reply.message.reasoning.as_deref(), Some("Plan: run ls"));
        assert_eq!(reply.message.tool_calls.len(), 1);
        assert_eq!(reply.message.tool_calls[0].id, "call_1");
        assert_eq!(reply.message.tool_calls[0].function.name, "shell");
        assert_eq!(
            reply.message.tool_calls[0].function.arguments,
            r#"{"command":"ls"}"#
        );
        let usage = reply.usage.unwrap();
        assert_eq!(usage.prompt_tokens, 152);
        assert_eq!(usage.cached_tokens, Some(40));
        assert_eq!(usage.completion_tokens, 628 + 1269);
        assert_eq!(usage.reasoning_tokens, Some(1269));
    }

    #[test]
    fn thinking_only_completed_interaction_returns_reasoning_only() {
        let stream = [
            json!({"event_type": "interaction.created", "interaction": {"object": "interaction"}}),
            json!({"event_type": "step.start", "index": 0, "step": {"type": "thought"}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_summary", "content": {"type": "text", "text": "pondering"}}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_signature", "signature": "sig_only"}}),
            json!({"event_type": "step.stop", "index": 0}),
            json!({"event_type": "interaction.completed", "interaction": {"status": "completed"}}),
        ];
        assert_eq!(
            decoded(&stream, true).unwrap_err().name(),
            Error::REASONING_ONLY
        );
    }

    #[test]
    fn encodes_stateless_replay_with_prefix_gated_thought_signature_and_multimodal_tool_result() {
        let to = Target {
            endpoint: "https://generativelanguage.googleapis.com/v1/interactions",
            model: "gemini-4-neon",
            max_tokens: Some(4096),
            effort: Some(Effort::High),
            cache_key: "sess",
            cache_ttl: Default::default(),
            reasoning: Default::default(),
        };
        let tool_schema = vec![json!({
            "name": "shell",
            "description": "run",
            "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}
        })];
        let turn1_msgs = vec![
            Message::system("be concise".into()),
            Message::user("check dir".into()),
        ];
        let req1 = request(
            &to,
            tool_schema.clone(),
            &turn1_msgs,
            &mut Urls::default(),
            lh_testkit::sha256,
        )
        .unwrap();
        assert_eq!(req1.body["store"], false);
        assert_eq!(req1.body["stream"], true);
        assert_eq!(req1.body["system_instruction"], "be concise");
        assert_eq!(req1.body["generation_config"]["thinking_level"], "high");
        assert_eq!(req1.body["generation_config"]["thinking_summaries"], "auto");
        assert_eq!(req1.body["generation_config"]["max_output_tokens"], 4096);

        let stream = [
            json!({"event_type": "interaction.created", "interaction": {"object": "interaction"}}),
            json!({"event_type": "step.start", "index": 0, "step": {"type": "thought"}}),
            json!({"event_type": "step.delta", "index": 0, "delta": {"type": "thought_signature", "signature": "sig_turn1"}}),
            json!({"event_type": "step.stop", "index": 0}),
            json!({"event_type": "step.start", "index": 1, "step": {"type": "function_call", "id": "call_1", "name": "shell", "arguments": {"command": "ls"}}}),
            json!({"event_type": "step.stop", "index": 1}),
            json!({"event_type": "interaction.completed", "interaction": {"status": "requires_action"}}),
        ];
        let mut assistant_msg = decoded(&stream, true).unwrap().message;
        let state = assistant_msg.provider_state.as_mut().unwrap();
        state.endpoint = to.endpoint.into();
        state.model = to.model.into();
        state.prefix = req1.prefix.clone();

        let png = Media::new(
            crate::media::Kind::Png,
            3,
            Some((1, 1)),
            lh_core::value::Id::try_from("a".repeat(64)).unwrap(),
        )
        .unwrap();
        let tool_msg = ToolMessage {
            tool_call_id: "call_1".into(),
            result: ToolResult::new(Status::Exited),
            content: "ok".into(),
            files: vec![png],
        };
        let mut urls = Urls::default();
        urls.insert(
            lh_core::value::Id::try_from("a".repeat(64)).unwrap(),
            "data:image/png;base64,AAAA".into(),
        );

        let turn2_msgs = vec![
            turn1_msgs[0].clone(),
            turn1_msgs[1].clone(),
            assistant_msg.into(),
            tool_msg.into(),
        ];
        let req2 = request(
            &to,
            tool_schema.clone(),
            &turn2_msgs,
            &mut urls,
            lh_testkit::sha256,
        )
        .unwrap();
        assert_eq!(req2.unsent, 0);
        let input = req2.body["input"].as_array().unwrap();
        assert_eq!(input[0]["type"], "user_input");
        assert_eq!(input[1]["type"], "thought");
        assert_eq!(input[1]["signature"], "sig_turn1");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_result");
        assert_eq!(input[3]["name"], "shell");
        assert_eq!(input[3]["result"][1]["type"], "image");
        assert_eq!(input[3]["result"][1]["data"], "AAAA");

        // Changing the system prompt changes the prefix, so the thought signature is dropped.
        let mut edited = turn2_msgs;
        edited[0] = Message::system("different rules".into());
        let req3 = request(&to, tool_schema, &edited, &mut urls, lh_testkit::sha256).unwrap();
        assert_eq!(req3.unsent, 1);
        assert!(
            req3.body["input"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s["type"] != "thought")
        );
    }

    #[test]
    fn parses_sse_error_event_and_incomplete_statuses() {
        let err_stream = [json!({
            "event_type": "error",
            "error": {"code": "missing_thought_signature", "message": "signature required"}
        })];
        let mut dec = Decoder::default();
        let err =
            super::super::feed(&mut dec, events(&err_stream, false).as_bytes(), 32).unwrap_err();
        assert_eq!(err.name(), Error::PROVIDER_ERROR);
        assert_eq!(
            dec.provider().and_then(|p| p.code.as_deref()),
            Some("missing_thought_signature")
        );

        let incomplete = [
            json!({"event_type": "interaction.created", "interaction": {"object": "interaction"}}),
            json!({"event_type": "interaction.completed", "interaction": {"status": "incomplete"}}),
        ];
        let err = decoded(&incomplete, true).unwrap_err();
        assert_eq!(err.name(), Error::INCOMPLETE_RESPONSE);
        assert!(
            err.facts()
                .contains(&Fact::Detail("reason", "incomplete".into()))
        );

        let cancelled = [
            json!({"event_type": "interaction.created", "interaction": {"object": "interaction"}}),
            json!({"event_type": "interaction.completed", "interaction": {"status": "cancelled"}}),
        ];
        let err = decoded(&cancelled, true).unwrap_err();
        assert_eq!(err.name(), Error::PROVIDER_ERROR);
        assert_ne!(err.name(), Error::CANCELLED);
        assert!(
            err.facts()
                .contains(&Fact::Reason("provider cancelled interaction".into()))
        );
    }

    #[test]
    fn records_streamed_function_call_names_in_order() {
        let stream = [
            json!({"event_type": "interaction.created", "interaction": {"object": "interaction"}}),
            json!({"event_type": "step.start", "index": 0, "step": {"type": "function_call", "id": "c1", "name": "shell", "arguments": {}}}),
            json!({"event_type": "step.stop", "index": 0}),
            json!({"event_type": "step.start", "index": 1, "step": {"type": "function_call", "id": "c2", "name": "mcp", "arguments": {}}}),
            json!({"event_type": "step.stop", "index": 1}),
            json!({"event_type": "interaction.completed", "interaction": {"status": "requires_action"}}),
        ];

        let mut dec = Decoder::default();
        super::super::feed(&mut dec, events(&stream, true).as_bytes(), 19).unwrap();
        assert_eq!(dec.out().calls, ["shell", "mcp"]);
    }
}
