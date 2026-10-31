//! Claude's Messages API. A reply's content blocks are its state: they go
//! back verbatim, thinking only while the history before it is unchanged.
use super::{
    CacheTtl, Decode, Effort, ModelResult, Prefix, REPLAY_LIMIT, Replaced, Request, Target, Wire,
    append, bounded, thinking,
};
use crate::{
    conversation::{self, Call, CallKind, Function, Message, Replay, Role},
    json::{self, field, text},
    usage::Usage,
};
use crate::{
    digest::{Digest, hex},
    error::{Error, Result},
    media::{Media, Urls},
    sse,
};
use serde_json::{Map, Value, json};

#[derive(Default)]
pub struct Decoder {
    started: bool,
    /// The content blocks as recorded, built from their deltas.
    blocks: Vec<Value>,
    /// The block streaming, by index.
    open: Option<usize>,
    /// Next block index while output is discarded for accounting.
    accounting_blocks: usize,
    /// The JSON a `tool_use` block's input streamed so far.
    input: String,
    content: String,
    reasoning: String,
    /// Bytes of block content kept.
    retained: usize,
    /// Bytes of tool input streamed.
    arguments: usize,
    /// Each usage field as last reported: `message_delta` counts are
    /// cumulative and replace those of `message_start`.
    usage: Map<String, Value>,
    stop: Option<String>,
    done: bool,
    replaced: Replaced,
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
        Ok(self.done)
    }
    fn accounting(&mut self, event: sse::Event) -> Result<bool> {
        let value = json::value(&event.data)?;
        let name = text(&value, "type")?;
        if !matches!(event.name.as_str(), "" | "message") && event.name != name {
            return Err(Error::new("InvalidStream"));
        }
        let known = matches!(
            name,
            "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
                | "message_delta"
                | "message_stop"
        );
        match name {
            "error" => return Err(Error::new("ProviderError")),
            "message_start" if !self.started => {
                self.started = true;
                self.count(field(&value, "message")?.get("usage"))?;
            }
            "message_start" => return Err(Error::new("InvalidStream")),
            _ if !known => {}
            _ if !self.started || self.stop.is_some() && name != "message_stop" => {
                return Err(Error::new("InvalidStream"));
            }
            "content_block_start" => {
                let index = index(&value)?;
                if self.open.is_some() || index != self.accounting_blocks {
                    return Err(Error::new("InvalidStream"));
                }
                if !field(&value, "content_block")?.is_object() {
                    return Err(Error::new("InvalidStream"));
                }
                self.open = Some(index);
                self.accounting_blocks += 1;
            }
            "content_block_delta" | "content_block_stop" => {
                if self.open != Some(index(&value)?) {
                    return Err(Error::new("InvalidStream"));
                }
                if name == "content_block_stop" {
                    self.open = None;
                } else if !field(&value, "delta")?.is_object() {
                    return Err(Error::new("InvalidStream"));
                }
            }
            "message_delta" => {
                if self.open.is_some() {
                    return Err(Error::new("InvalidStream"));
                }
                self.count(value.get("usage"))?;
                let reason = text(field(&value, "delta")?, "stop_reason")?;
                if reason.is_empty() {
                    return Err(Error::new("InvalidStream"));
                }
                self.stop = Some(reason.into());
            }
            _ => {
                if self.stop.is_none() || self.open.is_some() {
                    return Err(Error::new("InvalidStream"));
                }
                self.done = true;
            }
        }
        Ok(self.done)
    }
    fn terminal(&self) -> bool {
        self.done
    }
    fn usage(&self) -> Result<Option<Usage>> {
        if self.usage.is_empty() {
            return Ok(None);
        }
        Usage::anthropic(&Value::Object(self.usage.clone())).map(Some)
    }
    /// The reasoning is the thinking text, empty where the model hides it.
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
        if !self.done {
            // No `message_stop`: transient, so a retry is safe.
            return Err(Error::new("IncompleteStream"));
        }
        let message = assemble(&self.blocks)?;
        // A finish that contradicts the calls is the provider's own
        // word: the same request gets it again, so it is final (TRN07).
        if (self.stop.as_deref() == Some("tool_use")) == message.tool_calls.is_empty() {
            return Err(Error::new("InconsistentFinish"));
        }
        Ok(ModelResult {
            message,
            usage: self.usage()?,
            speed: Default::default(),
            replaced: self.replaced.clone(),
        })
    }
}
impl Decoder {
    fn data(&mut self, value: &Value, name: &str) -> Result<()> {
        let known = matches!(
            name,
            "content_block_start"
                | "content_block_delta"
                | "content_block_stop"
                | "message_delta"
                | "message_stop"
        );
        match name {
            "error" => {
                self.failure = value["error"]["message"].as_str().map(Into::into);
                Err(Error::new("ProviderError"))
            }
            "message_start" if !self.started => {
                self.started = true;
                self.count(field(value, "message")?.get("usage"))
            }
            "message_start" => Err(Error::new("InvalidStream")),
            // `ping`, and the event types the API may add.
            _ if !known => Ok(()),
            _ if !self.started || self.stop.is_some() && name != "message_stop" => {
                Err(Error::new("InvalidStream"))
            }
            "content_block_start" => self.start(value),
            "content_block_delta" => self.delta(value),
            "content_block_stop" => self.close(value),
            "message_delta" => self.finish(value),
            _ => {
                if self.stop.is_none() || self.open.is_some() {
                    return Err(Error::new("InvalidStream"));
                }
                self.done = true;
                Ok(())
            }
        }
    }
    fn start(&mut self, value: &Value) -> Result<()> {
        let index = index(value)?;
        if self.open.is_some() || index != self.blocks.len() {
            return Err(Error::new("InvalidStream"));
        }
        let start = field(value, "content_block")?;
        // A start block may hold the beginning of its content, which the
        // deltas extend.
        let (block, key) = match text(start, "type")? {
            "text" => (json!({"type":"text","text":""}), "text"),
            "thinking" => (
                json!({"type":"thinking","thinking":"","signature":""}),
                "thinking",
            ),
            "redacted_thinking" => (json!({"type":"redacted_thinking","data":""}), "data"),
            "tool_use" => {
                let (id, name) = (text(start, "id")?, text(start, "name")?);
                self.input.clear();
                (
                    json!({"type":"tool_use","id":id,"name":name,"input":{}}),
                    "",
                )
            }
            _ => return Err(Error::new("UnsupportedResponseItem")),
        };
        self.blocks.push(block);
        self.open = Some(index);
        match start.get(key).and_then(Value::as_str) {
            Some(piece) => self.add(index, key, piece),
            None => Ok(()),
        }
    }
    fn delta(&mut self, value: &Value) -> Result<()> {
        let index = index(value)?;
        if self.open != Some(index) {
            return Err(Error::new("InvalidStream"));
        }
        let delta = field(value, "delta")?;
        let (key, name) = match (text(delta, "type")?, self.blocks[index]["type"].as_str()) {
            ("text_delta", Some("text")) => ("text", "text"),
            ("thinking_delta", Some("thinking")) => ("thinking", "thinking"),
            ("signature_delta", Some("thinking")) => ("signature", "signature"),
            ("input_json_delta", Some("tool_use")) => ("input", "partial_json"),
            _ => return Err(Error::new("UnsupportedResponseEvent")),
        };
        self.add(index, key, text(delta, name)?)
    }
    /// Appends `piece` to the `key` of block `index`, and to what is shown.
    fn add(&mut self, index: usize, key: &str, piece: &str) -> Result<()> {
        if piece.len() > REPLAY_LIMIT - self.retained {
            return Err(Error::new("ResponseLimit"));
        }
        self.retained += piece.len();
        let block = &mut self.blocks[index];
        match key {
            "text" => append(&mut self.content, piece, conversation::TEXT_LIMIT)?,
            "thinking" if piece.is_empty() => {}
            "thinking" => {
                // Blocks are shown apart, as `summary` joins them.
                if block["thinking"] == "" && !self.reasoning.is_empty() {
                    append(&mut self.reasoning, "\n\n", conversation::TEXT_LIMIT)?;
                }
                append(&mut self.reasoning, piece, conversation::TEXT_LIMIT)?;
            }
            "input" => {
                self.arguments += piece.len();
                self.input.push_str(piece);
                return Ok(());
            }
            _ => {}
        }
        if let Value::String(text) = &mut block[key] {
            text.push_str(piece);
        }
        Ok(())
    }
    fn close(&mut self, value: &Value) -> Result<()> {
        let index = index(value)?;
        if self.open != Some(index) {
            return Err(Error::new("InvalidStream"));
        }
        self.open = None;
        let block = &mut self.blocks[index];
        if block["type"] != "tool_use" {
            return Ok(());
        }
        let mut arguments = std::mem::take(&mut self.input);
        if arguments.is_empty() {
            arguments = "{}".into();
        }
        if let Some(why) = conversation::repair(&mut arguments, false) {
            let id = block["id"].as_str().unwrap_or_default().to_owned();
            self.replaced.push((id, why));
        }
        block["input"] =
            json::strict(arguments.as_bytes()).map_err(|_| Error::new("InvalidToolCall"))?;
        Ok(())
    }
    fn finish(&mut self, value: &Value) -> Result<()> {
        if self.open.is_some() {
            return Err(Error::new("InvalidStream"));
        }
        self.count(value.get("usage"))?;
        let reason = text(field(value, "delta")?, "stop_reason")?;
        match reason {
            "end_turn" | "tool_use" => {}
            "refusal" => return Err(Error::new("ProviderRefusal")),
            // lh sets no stop sequence.
            "stop_sequence" => return Err(Error::new("InvalidStream")),
            // `max_tokens`, `pause_turn`, `model_context_window_exceeded`.
            _ => return Err(Error::new("IncompleteResponse")),
        }
        self.stop = Some(reason.into());
        Ok(())
    }
    fn count(&mut self, usage: Option<&Value>) -> Result<()> {
        let Some(usage) = usage.filter(|usage| !usage.is_null()) else {
            return Ok(());
        };
        let usage = usage.as_object().ok_or(Error::new("InvalidUsage"))?;
        for (key, value) in usage.iter().filter(|(_, value)| !value.is_null()) {
            self.usage.insert(key.clone(), value.clone());
        }
        Ok(())
    }
}
fn index(value: &Value) -> Result<usize> {
    super::index(value, "index")
}

/// Whether a thinking block can go back: with its text and signature, or
/// its redacted data.
fn whole(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("thinking") => block["thinking"].is_string() && block["signature"].is_string(),
        Some("redacted_thinking") => block["data"].is_string(),
        _ => false,
    }
}
fn assemble(blocks: &[Value]) -> Result<Message> {
    if !bounded(blocks) {
        return Err(Error::new("ResponseLimit"));
    }
    let mut message = Message::text(Role::Assistant, String::new());
    for block in blocks {
        match text(block, "type")? {
            "text" => append(
                message.content.as_mut().unwrap(),
                text(block, "text")?,
                conversation::TEXT_LIMIT,
            )?,
            "tool_use" => {
                let input = field(block, "input")?;
                let id = text(block, "id")?;
                if !input.is_object() || !crate::text::valid(id, 256) {
                    // The same request can ask again, so it is retried.
                    return Err(Error::new("InvalidToolCall"));
                }
                message.tool_calls.push(Call {
                    id: id.into(),
                    kind: CallKind::Function,
                    function: Function {
                        name: text(block, "name")?.into(),
                        arguments: input.to_string(),
                    },
                });
            }
            _ if whole(block) => {}
            "thinking" | "redacted_thinking" => return Err(Error::new("InvalidResponse")),
            _ => return Err(Error::new("UnsupportedResponseItem")),
        }
    }
    conversation::validate_calls(&message.tool_calls)?;
    // A completed reply without an answer or calls is asked for again.
    if message
        .content
        .as_deref()
        .is_some_and(|c| c.trim().is_empty())
        && message.tool_calls.is_empty()
    {
        return Err(Error::new(Error::EMPTY_RESPONSE));
    }
    super::sealed(
        message,
        Replay::new(Wire::AnthropicMessages, blocks.to_vec()),
    )
}

/// A background replay may change only the output cap. Budget-based thinking
/// couples that cap to its budget and cache identity, so never adjust or turn
/// it off to make a one-token request fit. Unknown thinking shapes also skip.
pub fn check_warming(body: &Value) -> Result<()> {
    let Some(thinking) = body.get("thinking") else {
        return Ok(());
    };
    if matches!(
        thinking.get("type").and_then(Value::as_str),
        Some("adaptive" | "disabled")
    ) && thinking.get("budget_tokens").is_none()
    {
        return Ok(());
    }
    Err(Error::new("UnsafeWarmThinking"))
}

/// The request body without `extra_body`, which the caller merges, the hash
/// of all it sends, and how many replies' thinking it leaves out.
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
        cache_ttl: ttl,
        ..
    } = to;
    let max_tokens = max_tokens.ok_or(Error::new("InvalidConfig").field("max_tokens"))?;
    // The system message, always first, is the request's `system`.
    let (system, messages) = match messages {
        [system, rest @ ..] if system.role == Role::System => {
            (system.content.as_deref().unwrap_or_default(), rest)
        }
        _ => ("", messages),
    };
    let tools: Vec<_> = (tools.into_iter())
        .map(|mut tool| {
            if let Some(tool) = tool.as_object_mut()
                && let Some(schema) = tool.remove("parameters")
            {
                tool.insert("input_schema".into(), schema);
            }
            tool
        })
        .collect();
    let tools = Value::from(tools);
    // The markers stay out of the hash: they do not void thinking.
    let mut prefix = Prefix::new(&tools, digest);
    prefix.add(&system.into());
    let mut wired = Vec::new();
    let mut unsent = 0;
    // A batch of tool results, and the files they viewed, in one user message.
    let mut results = Vec::new();
    let mut viewed = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        validate_replay(message)?;
        let value = match message.role {
            Role::System => return Err(Error::new("InvalidTranscript")),
            Role::User => {
                let text = message.content.as_deref().unwrap_or_default();
                let files = message.files.iter().map(|file| (String::new(), file));
                Some(json!({"role":"user","content":blocks(text, files, urls)}))
            }
            Role::Assistant => assistant(message, &prefix, &mut unsent, digest)?,
            Role::Tool => {
                let id = tool_id(message.tool_call_id.as_deref().unwrap_or_default(), digest);
                let mut result = json!({"type":"tool_result","tool_use_id":id});
                if let Some(content) = message.content.as_deref().filter(|c| !c.trim().is_empty()) {
                    result["content"] = content.into();
                }
                results.push(result);
                let files = message.files.iter();
                viewed.extend(files.map(|file| (format!("call {id}: "), file)));
                None
            }
        };
        let next = messages.get(index + 1);
        let value = match value {
            None if message.role == Role::Tool && next.is_none_or(|m| m.role != Role::Tool) => {
                let mut content = std::mem::take(&mut results);
                content.extend(blocks("", viewed.drain(..), urls));
                Some(json!({"role":"user","content":content}))
            }
            value => value,
        };
        if let Some(value) = value {
            prefix.add(&value);
            wired.push(value);
        }
    }
    let marker = match ttl {
        CacheTtl::FiveMinutes => json!({"type":"ephemeral"}),
        CacheTtl::OneHour => json!({"type":"ephemeral","ttl":"1h"}),
    };
    let mut request = json!({"model":model,"max_tokens":max_tokens,"messages":wired,"stream":true,
        "tools":tools,"cache_control":marker});
    // One marker ends the tools and system, which edits leave as they are;
    // the top-level one moves with the conversation's end.
    if !system.is_empty() {
        request["system"] = json!([{"type":"text","text":system,"cache_control":marker}]);
    }
    if let Some(value) = effort.and_then(Effort::wire) {
        request["output_config"] = json!({"effort": value});
    }
    Ok(Request {
        body: request,
        prefix: Some(prefix.hash()),
        unsent,
    })
}
/// A reply as sent after `prefix`: its own blocks, or its text and calls
/// after the thinking an edit kept. Thinking goes only after the prefix it
/// came after; once that changed, the API would refuse it.
fn assistant(
    message: &Message,
    prefix: &Prefix,
    unsent: &mut usize,
    digest: Digest,
) -> Result<Option<Value>> {
    let state = message.provider_state.as_ref();
    let holds = state.is_some_and(|replay| prefix.holds(replay));
    let thought = state.is_some_and(|replay| replay.output.iter().any(thinking));
    if thought && !holds && state.is_some_and(|replay| replay.prefix.is_some()) {
        *unsent += 1;
    }
    let output = state.map_or(&[][..], |replay| replay.output.as_slice());
    // The API refuses blank text blocks; thinking goes verbatim.
    let mut blocks: Vec<Value> = (output.iter())
        .filter(|block| holds || !thinking(block))
        .filter(|block| {
            block["type"] != "text" || block["text"].as_str().is_some_and(|t| !t.trim().is_empty())
        })
        .cloned()
        .collect();
    // Stored call IDs go through tool_id, as the results' IDs do.
    for block in &mut blocks {
        if block["type"] == "tool_use" {
            let id = tool_id(block["id"].as_str().unwrap_or_default(), digest);
            block["id"] = id.into();
        }
    }
    if only_thinking(output) {
        if let Some(text) = message.content.as_deref().filter(|c| !c.trim().is_empty()) {
            blocks.push(json!({"type":"text","text":text}));
        }
        for call in &message.tool_calls {
            let input = json::strict(call.function.arguments.as_bytes())
                .map_err(|_| Error::new("InvalidToolCall"))?;
            let id = tool_id(&call.id, digest);
            blocks.push(json!({"type":"tool_use","id":id,"name":call.function.name,"input":input}));
        }
    }
    // A foreign thinking-only reply or an edit can leave nothing this wire
    // can send. Omit only its empty projection, not the stored message or any
    // eligible thinking. An omitted turn must not extend the replay prefix.
    Ok((!blocks.is_empty()).then(|| json!({"role":"assistant","content":blocks})))
}
/// A call ID as Claude takes it (`^[a-zA-Z0-9_-]{1,64}$`). One that fits
/// goes unchanged, unless it starts with `lh_`, the prefix of hashed IDs, so
/// no two IDs go out as one. Any other goes as `lh_` and 16 hex digits of its
/// SHA-256, the same in every request.
fn tool_id(id: &str, digest: Digest) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-".contains(c);
    if (1..=64).contains(&id.len()) && id.chars().all(plain) && !id.starts_with("lh_") {
        return id.into();
    }
    format!("lh_{}", hex(&digest(id.as_bytes())[..8]))
}
/// Content blocks: `text`, then each file's label after its prefix, and the
/// file.
fn blocks<'a>(
    text: &str,
    files: impl Iterator<Item = (String, &'a Media)>,
    urls: &mut Urls,
) -> Vec<Value> {
    let block = |text: &str| json!({"type":"text","text":text});
    let mut blocks: Vec<_> = (!text.trim().is_empty())
        .then(|| block(text))
        .into_iter()
        .collect();
    for (prefix, file) in files {
        blocks.push(block(&(prefix + &file.label())));
        let url = urls.take(&file.sha256);
        let data = url
            .split_once(";base64,")
            .map_or(url.as_str(), |(_, data)| data);
        let source = json!({"type":"base64","media_type":file.kind.mime(),"data":data});
        blocks.push(match file.kind.pixels() {
            true => json!({"type":"image","source":source}),
            false => json!({"type":"document","source":source,"title":file.filename()}),
        });
    }
    blocks
}

/// A reply's state is its content blocks, which must say exactly what the
/// message's text and calls say, or after an edit only its thinking.
pub fn validate_replay(message: &Message) -> Result<()> {
    let edit = |blocks: &[Value]| only_thinking(blocks).then(|| blocks.iter().all(whole));
    super::replays(message, edit, assemble)
}
fn only_thinking(blocks: &[Value]) -> bool {
    blocks.iter().all(thinking)
}
/// The readable thinking of a reply: `None` without thinking blocks, empty
/// when the model showed none of it.
pub fn summary(replay: &Replay) -> Option<String> {
    let blocks = replay.output.iter().filter(|block| thinking(block));
    let mut found = false;
    let mut parts = Vec::new();
    for block in blocks {
        found = true;
        parts.extend(block["thinking"].as_str().filter(|text| !text.is_empty()));
    }
    found.then(|| parts.join("\n\n"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::feed;
    use lh_testkit::fuzz;
    fn tool() -> Vec<Value> {
        vec![conversation::shell_schema(
            include_str!("../../../lh-config/src/prompts/shell.md"),
            60,
            &[],
        )]
    }
    /// `values` as named SSE events.
    fn stream(values: &[Value]) -> String {
        (values.iter())
            .map(|value| {
                format!(
                    "event: {}\ndata: {value}\n\n",
                    value["type"].as_str().unwrap()
                )
            })
            .collect()
    }
    fn start(content: Value) -> Value {
        json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant",
            "content":content,"stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1,
            "cache_read_input_tokens":200,"cache_creation_input_tokens":30}}})
    }
    fn block(index: usize, start: Value, deltas: &[Value]) -> Vec<Value> {
        let mut values =
            vec![json!({"type":"content_block_start","index":index,"content_block":start})];
        values.extend(
            (deltas.iter())
                .map(|delta| json!({"type":"content_block_delta","index":index,"delta":delta})),
        );
        values.push(json!({"type":"content_block_stop","index":index}));
        values
    }
    fn end(reason: &str) -> [Value; 2] {
        [
            json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ]
    }
    /// A reply that thinks, says something, and calls the shell.
    fn calling() -> Vec<Value> {
        let mut values = vec![start(json!([])), json!({"type":"ping"})];
        values.extend(block(
            0,
            json!({"type":"thinking","thinking":"","signature":""}),
            &[
                json!({"type":"thinking_delta","thinking":"Let me"}),
                json!({"type":"thinking_delta","thinking":" look."}),
                json!({"type":"signature_delta","signature":"c2ln"}),
            ],
        ));
        values.push(json!({"type":"some_future_event"}));
        values.extend(block(
            1,
            json!({"type":"redacted_thinking","data":"ZGF0YQ=="}),
            &[],
        ));
        values.extend(block(
            2,
            json!({"type":"text","text":"Lis"}),
            &[json!({"type":"text_delta","text":"ting."})],
        ));
        values.extend(block(
            3,
            json!({"type":"tool_use","id":"toolu_1","name":"shell","input":{}}),
            &[
                json!({"type":"input_json_delta","partial_json":"{\"comm"}),
                json!({"type":"input_json_delta","partial_json":"and\": \"ls\"}"}),
            ],
        ));
        values.extend(end("tool_use"));
        values
    }
    fn decode(values: &[Value]) -> (Decoder, Result<()>) {
        let mut decoder = Decoder::default();
        let result = feed(&mut decoder, stream(values).as_bytes(), 7);
        (decoder, result)
    }
    fn decoded(values: &[Value]) -> Result<ModelResult> {
        let (decoder, result) = decode(values);
        result.and_then(|()| decoder.result())
    }
    fn failure(values: &[Value]) -> &'static str {
        decoded(values).unwrap_err().name()
    }
    /// `reply` as the provider gave it to a request of `before`.
    fn after(before: &[Message], mut reply: Message) -> Message {
        let sent = send(before, CacheTtl::OneHour).unwrap();
        if let Some(state) = &mut reply.provider_state {
            state.prefix = sent.prefix;
        }
        reply
    }
    fn send(messages: &[Message], ttl: CacheTtl) -> Result<Request> {
        let effort = Some(Effort::High);
        request(
            &Target {
                model: "claude",
                max_tokens: Some(64),
                effort,
                cache_ttl: ttl,
                ..Target::default()
            },
            tool(),
            messages,
            &mut Urls::default(),
            lh_testkit::sha256,
        )
    }

    #[test]
    fn a_reply_keeps_its_blocks_verbatim_and_shows_its_thinking() {
        let (decoder, result) = decode(&calling());
        result.unwrap();
        assert_eq!(decoder.shown(), ("Listing.", "Let me look."));
        let reply = decoder.result().unwrap();
        let message = reply.message;
        assert_eq!(message.content.as_deref(), Some("Listing."));
        assert_eq!(
            message.tool_calls,
            [Call::shell("toolu_1".into(), r#"{"command":"ls"}"#.into())]
        );
        let output = &message.provider_state.as_ref().unwrap().output;
        assert_eq!(
            output[..],
            [
                json!({"type":"thinking","thinking":"Let me look.","signature":"c2ln"}),
                json!({"type":"redacted_thinking","data":"ZGF0YQ=="}),
                json!({"type":"text","text":"Listing."}),
                json!({"type":"tool_use","id":"toolu_1","name":"shell","input":{"command":"ls"}}),
            ]
        );
        // The prompt counts the cache; `message_delta` updates the output.
        let usage = reply.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (240, 7));
        assert_eq!(
            (usage.cached_tokens, usage.cache_write_tokens),
            (Some(200), Some(30))
        );
        validate_replay(&message).unwrap();
        assert_eq!(
            summary(message.provider_state.as_ref().unwrap()).as_deref(),
            Some("Let me look.")
        );
    }
    #[test]
    fn broken_or_unfinished_replies_fail_by_name() {
        let text = || block(0, json!({"type":"text","text":"hi"}), &[]);
        let reply = |reason: &str| [vec![start(json!([]))], text(), end(reason).to_vec()].concat();
        assert!(decoded(&reply("end_turn")).is_ok());
        let cases = [
            (reply("refusal"), "ProviderRefusal"),
            (reply("max_tokens"), "IncompleteResponse"),
            (reply("pause_turn"), "IncompleteResponse"),
            (reply("stop_sequence"), "InvalidStream"),
            // Calls must come with `tool_use`, and only with it.
            (reply("tool_use"), "InconsistentFinish"),
            (reply("end_turn")[..4].to_vec(), "IncompleteStream"),
            (
                [vec![start(json!([]))], text(), text()].concat(),
                "InvalidStream",
            ),
            (
                [
                    vec![start(json!([]))],
                    block(0, json!({"type":"server_tool_use"}), &[]),
                ]
                .concat(),
                "UnsupportedResponseItem",
            ),
            (
                [
                    vec![start(json!([]))],
                    block(0, json!({"type":"text","text":""}), &[]),
                    end("end_turn").to_vec(),
                ]
                .concat(),
                "EmptyResponse",
            ),
            (
                [
                    vec![start(json!([]))],
                    block(0, json!({"type":"text","text":" \n"}), &[]),
                    end("end_turn").to_vec(),
                ]
                .concat(),
                "EmptyResponse",
            ),
            (
                vec![
                    start(json!([])),
                    json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
                ],
                "ProviderError",
            ),
        ];
        for (values, name) in cases {
            assert_eq!(failure(&values), name, "{values:?}");
        }
        let error =
            json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}});
        let (decoder, _) = decode(&[start(json!([])), error]);
        assert_eq!(decoder.failure(), Some("Overloaded"));
        // An event's name must be its type.
        let mut decoder = Decoder::default();
        let named = "event: ping\ndata: {\"type\":\"message_stop\"}\n\n";
        assert_eq!(
            feed(&mut decoder, named.as_bytes(), 64).unwrap_err().name(),
            "InvalidStream"
        );
    }
    #[test]
    fn a_request_marks_the_cache_and_needs_a_limit() {
        let messages = [
            Message::text(Role::System, "Be brief.".into()),
            Message::text(Role::User, "hi".into()),
        ];
        let body = send(&messages, CacheTtl::OneHour).unwrap().body;
        let marker = json!({"type":"ephemeral","ttl":"1h"});
        let mut shell = tool().remove(0);
        let schema = shell.as_object_mut().unwrap().remove("parameters").unwrap();
        shell["input_schema"] = schema;
        assert_eq!(
            body,
            json!({
                "model":"claude","max_tokens":64,"stream":true,"tools":[shell],
                "system":[{"type":"text","text":"Be brief.","cache_control":marker}],
                "messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}],
                "cache_control":marker,"output_config":{"effort":"high"},
            })
        );
        let body = send(&messages, CacheTtl::FiveMinutes).unwrap().body;
        assert_eq!(body["cache_control"], json!({"type":"ephemeral"}));
        // Without a system prompt there is no `system`.
        assert!(
            send(&messages[1..], CacheTtl::OneHour)
                .unwrap()
                .body
                .get("system")
                .is_none()
        );
        let none = request(
            &Target {
                model: "claude",
                max_tokens: None,
                effort: None,
                cache_ttl: CacheTtl::OneHour,
                ..Target::default()
            },
            tool(),
            &messages,
            &mut Urls::default(),
            lh_testkit::sha256,
        );
        let error = none.unwrap_err();
        assert_eq!(
            (error.name(), error.to_string().contains("max_tokens")),
            ("InvalidConfig", true)
        );
        let mut late = messages.to_vec();
        late.push(Message::text(Role::System, "more".into()));
        assert_eq!(
            send(&late, CacheTtl::OneHour).unwrap_err().name(),
            "InvalidTranscript"
        );
    }
    #[test]
    fn thinking_goes_back_only_after_the_history_it_came_after() {
        let system = Message::text(Role::System, "Be brief.".into());
        let user = Message::text(Role::User, "list".into());
        let mut history = vec![system, user];
        let reply = decoded(&calling()).unwrap().message;
        history.push(after(&history, reply));
        let result = conversation::ToolResult::new(conversation::Status::Exited);
        history.push(Message::tool("toolu_1".into(), result, "a b".into()));
        let first = send(&history, CacheTtl::OneHour).unwrap();
        let wired = first.body["messages"].as_array().unwrap().clone();
        assert_eq!(first.unsent, 0);
        assert_eq!(
            wired[1]["content"],
            json!(history[2].provider_state.as_ref().unwrap().output)
        );
        assert_eq!(
            wired[2],
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"a b"}]})
        );
        // The next request extends this one byte for byte.
        history.push(after(
            &history,
            Message::text(Role::Assistant, "done".into()),
        ));
        history.push(Message::text(Role::User, "more".into()));
        let next = send(&history, CacheTtl::OneHour).unwrap().body;
        let text = |body: &Value| body["messages"].to_string();
        let sent = text(&first.body);
        assert!(text(&next).starts_with(&sent[..sent.len() - 1]));
        // An edit before the reply drops its thinking, and says so.
        history[1].content = Some("list all".into());
        let edited = send(&history, CacheTtl::OneHour).unwrap();
        assert_eq!(edited.unsent, 1);
        assert_eq!(
            edited.body["messages"][1]["content"],
            json!([
                {"type":"text","text":"Listing."},
                {"type":"tool_use","id":"toolu_1","name":"shell","input":{"command":"ls"}},
            ])
        );
        // So do new instructions; a reply without thinking is not counted.
        history[1].content = Some("list".into());
        history[0].content = Some("Be terse.".into());
        assert_eq!(send(&history, CacheTtl::OneHour).unwrap().unsent, 1);
    }
    #[test]
    fn an_edited_reply_keeps_its_thinking_before_new_text() {
        let user = Message::text(Role::User, "list".into());
        let mut history = vec![user];
        let reply = decoded(&calling()).unwrap().message;
        let mut reply = after(&history, reply);
        let state = Wire::AnthropicMessages
            .edited(reply.provider_state.as_ref().unwrap())
            .unwrap();
        assert_eq!(state.output.len(), 2);
        assert_eq!(state.prefix, reply.provider_state.as_ref().unwrap().prefix);
        reply.provider_state = Some(state);
        reply.content = Some("Edited.".into());
        reply.tool_calls.clear();
        validate_replay(&reply).unwrap();
        history.push(reply);
        let body = send(&history, CacheTtl::OneHour).unwrap().body;
        let content = &body["messages"][1]["content"];
        assert_eq!(content[1]["type"], "redacted_thinking");
        assert_eq!(content[2], json!({"type":"text","text":"Edited."}));
        assert_eq!(content.as_array().unwrap().len(), 3);
        // Without thinking, nothing is kept.
        let text = Replay::new(
            Wire::AnthropicMessages,
            vec![json!({"type":"text","text":"x"})],
        );
        assert!(Wire::AnthropicMessages.edited(&text).is_none());
    }
    #[test]
    fn empty_assistant_projections_are_omitted_without_empty_result_batches() {
        for text in ["", " \n"] {
            let empty = Message::text(Role::Assistant, text.into());
            for mut history in [
                vec![Message::text(Role::User, "list".into())],
                called(&["c".into()]),
            ] {
                let before = send(&history, CacheTtl::OneHour).unwrap().body;
                history.push(empty.clone());
                let sent = send(&history, CacheTtl::OneHour).unwrap();
                assert_eq!(sent.body, before);
                assert_eq!(sent.unsent, 0);
                history.push(Message::text(Role::Assistant, "answer".into()));
                history.push(Message::text(Role::User, "more".into()));
                let sent = send(&history, CacheTtl::OneHour).unwrap().body;
                let messages = sent["messages"].as_array().unwrap();
                assert_eq!(messages.last().unwrap()["role"], "user");
                assert!(
                    messages
                        .iter()
                        .all(|m| !m["content"].as_array().unwrap().is_empty())
                );
                let results = messages
                    .iter()
                    .flat_map(|m| m["content"].as_array().unwrap())
                    .filter(|b| b["type"] == "tool_result")
                    .count();
                assert_eq!(
                    results,
                    usize::from(history.iter().any(|m| m.role == Role::Tool))
                );
            }
        }
    }

    #[test]
    fn thinking_only_projection_is_kept_until_its_prefix_changes() {
        let mut history = vec![Message::text(Role::User, "list".into())];
        let mut reply = after(&history, decoded(&calling()).unwrap().message);
        reply.provider_state =
            Wire::AnthropicMessages.edited(reply.provider_state.as_ref().unwrap());
        reply.content = Some(String::new());
        reply.tool_calls.clear();
        history.push(reply);
        history.push(Message::text(Role::User, "more".into()));
        let kept = send(&history, CacheTtl::OneHour).unwrap();
        assert_eq!(kept.unsent, 0);
        assert_eq!(
            kept.body["messages"][1]["content"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        history[0].content = Some("changed".into());
        let omitted = send(&history, CacheTtl::OneHour).unwrap();
        assert_eq!(omitted.unsent, 1);
        assert_eq!(omitted.body["messages"].as_array().unwrap().len(), 2);
        assert!(
            omitted.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m["role"] == "user")
        );
    }
    #[test]
    fn blank_text_is_not_sent_back() {
        let mut reply = decoded(&calling()).unwrap().message;
        // A blank line before a call; the API refuses a blank text block.
        reply.provider_state.as_mut().unwrap().output[2]["text"] = "\n\n".into();
        reply.content = Some("\n\n".into());
        let result = conversation::ToolResult::new(conversation::Status::Exited);
        let history = [
            Message::text(Role::User, "list".into()),
            reply,
            Message::tool("toolu_1".into(), result, "a b".into()),
        ];
        let body = send(&history, CacheTtl::OneHour).unwrap().body;
        assert_eq!(
            body["messages"][1]["content"],
            json!([{"type":"tool_use","id":"toolu_1","name":"shell","input":{"command":"ls"}}])
        );
    }
    #[test]
    fn a_state_that_differs_from_its_message_is_refused() {
        let reply = decoded(&calling()).unwrap().message;
        let mut changed = reply.clone();
        changed.content = Some("other".into());
        let mut unsigned = reply.clone();
        unsigned.provider_state = Some(Replay::new(
            Wire::AnthropicMessages,
            vec![json!({"type":"thinking","thinking":"x"})],
        ));
        let mut user = Message::text(Role::User, "hi".into());
        user.provider_state = reply.provider_state.clone();
        for message in [changed, unsigned, user] {
            assert_eq!(
                validate_replay(&message).unwrap_err().name(),
                "IncompatibleContinuation"
            );
        }
    }
    #[test]
    fn tool_results_and_their_files_go_in_one_user_message() {
        let file = Media {
            kind: crate::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: "b".repeat(64),
            name: None,
        };
        let mut urls = Urls::default();
        urls.insert(file.sha256.clone(), "data:image/png;base64,AAAA".into());
        let mut calls = Message::text(Role::Assistant, String::new());
        calls.tool_calls = vec![
            Call::shell("c1".into(), "{}".into()),
            Call::shell("c2".into(), "{}".into()),
        ];
        let result = conversation::ToolResult::new(conversation::Status::Exited);
        let mut viewed = Message::tool("c1".into(), result.clone(), "exit 0".into());
        viewed.files = vec![file];
        let messages = [
            Message::text(Role::User, "go".into()),
            calls,
            viewed,
            Message::tool("c2".into(), result, String::new()),
        ];
        let body = request(
            &Target {
                model: "m",
                max_tokens: Some(8),
                effort: None,
                cache_ttl: CacheTtl::OneHour,
                ..Target::default()
            },
            tool(),
            &messages,
            &mut urls,
            lh_testkit::sha256,
        )
        .unwrap()
        .body;
        let wired = body["messages"].as_array().unwrap();
        assert_eq!(wired.len(), 3);
        assert_eq!(
            wired[1]["content"],
            json!([
                {"type":"tool_use","id":"c1","name":"shell","input":{}},
                {"type":"tool_use","id":"c2","name":"shell","input":{}},
            ])
        );
        let source = json!({"type":"base64","media_type":"image/png","data":"AAAA"});
        assert_eq!(
            wired[2],
            json!({"role":"user","content":[
                {"type":"tool_result","tool_use_id":"c1","content":"exit 0"},
                {"type":"tool_result","tool_use_id":"c2"},
                {"type":"text","text":"call c1: image/png 1x1, 10 bytes"},
                {"type":"image","source":source},
            ]})
        );
        assert!(body.get("output_config").is_none());
    }
    /// A reply that calls `ids`, after a user message, and their results.
    fn called(ids: &[String]) -> Vec<Message> {
        let mut reply = Message::text(Role::Assistant, String::new());
        reply.tool_calls = (ids.iter())
            .map(|id| Call::shell(id.clone(), "{}".into()))
            .collect();
        let result = conversation::ToolResult::new(conversation::Status::Exited);
        let results = (ids.iter()).map(|id| Message::tool(id.clone(), result.clone(), "ok".into()));
        [Message::text(Role::User, "go".into()), reply]
            .into_iter()
            .chain(results)
            .collect()
    }
    /// The call IDs a request sends, in its `tool_use` and its `tool_result`
    /// blocks.
    fn sent_ids(body: &Value) -> (Vec<String>, Vec<String>) {
        let ids = |message: &Value, key: &str| -> Vec<String> {
            let blocks = message["content"].as_array().unwrap().iter();
            blocks
                .filter_map(|block| block[key].as_str().map(String::from))
                .collect()
        };
        let messages = &body["messages"];
        (ids(&messages[1], "id"), ids(&messages[2], "tool_use_id"))
    }
    #[test]
    fn call_ids_go_as_claude_takes_them_in_use_and_result() {
        let claude = |id: &str| {
            (1..=64).contains(&id.len())
                && (id.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        let plain = ["a", "Z", "0", "_", "-"];
        let other = [
            ".",
            ":",
            "functions.shell:0",
            "call_",
            "lh_",
            "é",
            "🙂",
            " ",
            "/",
            "\t",
        ];
        let seen = std::cell::RefCell::new(std::collections::HashMap::new());
        fuzz!(300, |rng| {
            let mut ids: Vec<String> = Vec::new();
            for _ in 0..rng.range(1..=4) {
                // Plain IDs on both sides of 64 bytes, or any the log takes.
                let mut id: String = match rng.chance(40) {
                    true => (0..rng.range(1..=80)).map(|_| *rng.pick(&plain)).collect(),
                    false => (0..rng.range(1..=40))
                        .map(|_| *rng.pick(&[&plain[..], &other[..]].concat()))
                        .collect(),
                };
                while id.len() > 256 {
                    id.pop();
                }
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            let messages = called(&ids);
            let body = send(&messages, CacheTtl::OneHour).unwrap().body;
            assert_eq!(send(&messages, CacheTtl::OneHour).unwrap().body, body);
            let (uses, results) = sent_ids(&body);
            assert_eq!(uses, results);
            assert_eq!(uses.len(), ids.len());
            for (id, sent) in ids.iter().zip(&uses) {
                assert!(claude(sent), "{id:?} went as {sent:?}");
                // Unchanged exactly when Claude takes it and it is not a hash.
                let kept = claude(id) && !id.starts_with("lh_");
                assert_eq!(sent == id, kept, "{id:?} went as {sent:?}");
                let mut seen = seen.borrow_mut();
                let first = seen.entry(sent.clone()).or_insert_with(|| id.clone());
                assert_eq!(first, id, "two IDs went as {sent:?}");
            }
        });
    }
    #[test]
    fn a_chat_call_id_goes_to_claude_hashed() {
        let mut messages = called(&["functions.shell:0".into()]);
        let file = Media {
            kind: crate::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: "b".repeat(64),
            name: None,
        };
        messages[2].files = vec![file.clone()];
        let mut urls = Urls::default();
        urls.insert(file.sha256, "data:image/png;base64,AAAA".into());
        let sent = request(
            &Target {
                model: "m",
                max_tokens: Some(8),
                effort: None,
                cache_ttl: CacheTtl::OneHour,
                ..Target::default()
            },
            tool(),
            &messages,
            &mut urls,
            lh_testkit::sha256,
        )
        .unwrap();
        let (uses, results) = sent_ids(&sent.body);
        assert_eq!(uses, ["lh_0e09fe379e5a69a5"]);
        assert_eq!(results, uses);
        let label = &sent.body["messages"][2]["content"][1]["text"];
        assert_eq!(label, "call lh_0e09fe379e5a69a5: image/png 1x1, 10 bytes");
    }
    #[test]
    fn a_call_id_that_looks_like_a_hash_is_hashed_again() {
        let messages = called(&["functions.shell:0".into(), "lh_0e09fe379e5a69a5".into()]);
        let body = send(&messages, CacheTtl::OneHour).unwrap().body;
        let (uses, results) = sent_ids(&body);
        assert_eq!(uses, ["lh_0e09fe379e5a69a5", "lh_c5136db9eb11ec73"]);
        assert_eq!(results, uses);
    }
    #[test]
    fn a_sealed_reply_sends_its_call_ids_as_its_results_do() {
        let mut reply = decoded(&calling()).unwrap().message;
        reply.tool_calls[0].id = "a.b".into();
        if let Some(state) = &mut reply.provider_state {
            state.output[3]["id"] = "a.b".into();
        }
        let result = conversation::ToolResult::new(conversation::Status::Exited);
        let history = [
            Message::text(Role::User, "list".into()),
            reply,
            Message::tool("a.b".into(), result, "a b".into()),
        ];
        let body = send(&history, CacheTtl::OneHour).unwrap().body;
        let (uses, results) = sent_ids(&body);
        assert_eq!(uses, ["lh_2e7336dc8eba87ef"]);
        assert_eq!(results, uses);
    }
}
