//! Claude's Messages API. A reply's content blocks are its state: they go
//! back verbatim, thinking only while the history before it is unchanged.
use super::{
    CacheTtl, Decode, Effort, ModelResult, PROVIDER_REFUSAL, Prefix, REPLAY_LIMIT, Replaced,
    Request, Streamed, Target, ToolBatch, Wire, append, bounded, ensure_non_empty, incomplete,
    media_parts, thinking, typed_event,
};
use crate::{
    conversation::{self, Call, CallKind, Function, Message, Prompt, Replay, Role},
    json::{self, field, text},
    usage::Usage,
};
use crate::{
    digest::{Digest, hex},
    error::{Error, Result},
    media::{Media, Urls},
    sse,
};
use serde_json::{Value, json};

#[derive(Default)]
pub struct Decoder {
    started: bool,
    blocks: Vec<Value>,
    /// The block streaming, by index.
    open: Option<usize>,
    /// The next block index in the sequence.
    next_block: usize,
    /// The JSON a `tool_use` block's input streamed so far.
    input: String,
    /// The reasoning is the thinking text, empty where the model hides it.
    out: Streamed,
    /// Bytes of block content kept.
    retained: usize,
    /// Cumulative token counts reported across `message_start` and
    /// `message_delta`.
    usage: AnthropicCounts,
    stop: Option<String>,
    done: bool,
    replaced: Replaced,
}
impl Decode for Decoder {
    const LIMIT: usize = REPLAY_LIMIT;
    fn event(&mut self, event: sse::Event) -> Result<bool> {
        typed_event(&event, |value, name| self.event_inner(value, name))
    }
    fn terminal(&self) -> bool {
        self.done
    }
    fn rejection(&self) -> Option<Error> {
        match self.stop.as_deref() {
            None | Some("end_turn" | "tool_use") => None,
            Some("refusal") => Some(Error::new(PROVIDER_REFUSAL)),
            Some("model_context_window_exceeded") => Some(Error::new(Error::CONTEXT_TOO_LARGE)),
            Some(reason) => Some(incomplete(Some(reason))),
        }
    }
    fn usage(&self) -> Result<Option<Usage>> {
        // Accounting is not the reply: a usage that never named its counts
        // leaves them unknown rather than failing a stream that answered.
        Ok(self.usage.to_usage())
    }
    fn out(&self) -> &Streamed {
        &self.out
    }
    fn state(&self) -> [usize; 4] {
        [
            self.blocks.len(),
            usize::from(self.open.is_some()),
            usize::from(self.stop.is_some()),
            self.retained,
        ]
    }
    fn result(&self) -> Result<ModelResult> {
        if let Some(error) = self.rejection() {
            return Err(error);
        }
        if !self.done {
            // Missing message_stop is transient only without a semantic end.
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
    fn event_inner(&mut self, value: &Value, name: &str) -> Result<bool> {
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
                self.out.failure = Some(crate::diagnostic::Provider::parse(value));
                return Err(Error::new("ProviderError"));
            }
            "message_start" if !self.started => {
                self.started = true;
                self.count(field(value, "message")?.get("usage"));
            }
            "message_start" => return Err(Error::new("InvalidStream")),
            // `ping`, and the event types the API may add.
            _ if !known => {}
            _ if !self.started
                || self.stop.is_some() && !matches!(name, "message_delta" | "message_stop") =>
            {
                return Err(Error::new("InvalidStream"));
            }
            "content_block_start" => {
                let index = index(value)?;
                if self.open.is_some() || index != self.next_block {
                    return Err(Error::new("InvalidStream"));
                }
                self.start(value, index)?;
                self.open = Some(index);
                self.next_block += 1;
            }
            "content_block_delta" => {
                let index = index(value)?;
                if self.open != Some(index) {
                    return Err(Error::new("InvalidStream"));
                }
                self.delta(value, index)?;
            }
            "content_block_stop" => {
                let index = index(value)?;
                if self.open != Some(index) {
                    return Err(Error::new("InvalidStream"));
                }
                self.open = None;
                self.close(index)?;
            }
            "message_delta" => {
                if self.open.is_some() {
                    return Err(Error::new("InvalidStream"));
                }
                self.count(value.get("usage"));
                if let Some(reason) = json::optional(field(value, "delta")?, "stop_reason")? {
                    // lh sets no stop sequence; preserve this protocol failure.
                    if reason == "stop_sequence" {
                        return Err(Error::new("InvalidStream"));
                    }
                    if reason.is_empty() {
                        return Err(incomplete(None));
                    }
                    if self.stop.as_deref().is_some_and(|prior| prior != reason) {
                        return Err(Error::new("InvalidStream"));
                    }
                    self.stop = Some(reason.into());
                }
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
    fn start(&mut self, value: &Value, index: usize) -> Result<()> {
        if index != self.blocks.len() {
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
                self.out.push_call(name);
                // A call sent whole says its arguments here, and no delta
                // follows: they are the call's unless deltas bring them.
                let input = match start.get("input") {
                    Some(Value::Object(said)) => Value::Object(said.clone()),
                    _ => json!({}),
                };
                (
                    json!({"type":"tool_use","id":id,"name":name,"input":input}),
                    "",
                )
            }
            _ => return Err(Error::new("UnsupportedResponseItem")),
        };
        self.blocks.push(block);
        self.open = Some(index);

        if let Some(piece) = start.get(key).and_then(Value::as_str) {
            self.add(index, key, piece)?;
        }

        // A thought that begins signed, as one sent whole does, is not
        // taken back without its signature.
        let signed = start.get("signature").and_then(Value::as_str);
        match signed.filter(|_| key == "thinking") {
            Some(signature) => self.add(index, "signature", signature),
            None => Ok(()),
        }
    }
    fn delta(&mut self, value: &Value, index: usize) -> Result<()> {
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
    fn add(&mut self, index: usize, key: &str, piece: &str) -> Result<()> {
        if piece.len() > REPLAY_LIMIT - self.retained {
            return Err(Error::new("ResponseLimit"));
        }
        self.retained += piece.len();
        let block = &mut self.blocks[index];
        match key {
            "text" => append(&mut self.out.content, piece, conversation::TEXT_LIMIT)?,
            "thinking" if piece.is_empty() => {}
            "thinking" => {
                // Blocks are shown apart, as `summary` joins them.
                if block["thinking"] == "" && !self.out.reasoning.is_empty() {
                    append(&mut self.out.reasoning, "\n\n", conversation::TEXT_LIMIT)?;
                }
                append(&mut self.out.reasoning, piece, conversation::TEXT_LIMIT)?;
            }
            "input" => {
                self.out.arguments += piece.len();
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
    fn close(&mut self, index: usize) -> Result<()> {
        let block = &mut self.blocks[index];
        if block["type"] != "tool_use" {
            return Ok(());
        }
        let mut arguments = std::mem::take(&mut self.input);
        let said = block["input"]
            .as_object()
            .is_some_and(|said| !said.is_empty());
        match (arguments.is_empty(), said) {
            // No delta came: the arguments are what the start said, or none.
            (true, _) => return Ok(()),
            (false, false) => {}
            // Said whole and then in pieces is two calls' worth of one.
            (false, true) => return Err(Error::new("InvalidStream")),
        }
        if let Some(why) = conversation::repair(&mut arguments, false) {
            let id = block["id"].as_str().unwrap_or_default().to_owned();
            self.replaced.push((id, why));
        }
        block["input"] =
            json::strict(arguments.as_bytes()).map_err(|_| Error::new("InvalidToolCall"))?;
        Ok(())
    }
    /// Takes the usage a frame reports. An object that is not usage at all
    /// is ignored, as accounting never fails a reply.
    fn count(&mut self, usage: Option<&Value>) {
        self.usage.absorb(usage);
    }
}

/// Cumulative Claude usage counts reported across `message_start` and
/// `message_delta`. Token counts within a reply never shrink, so lower repeats
/// are ignored while missing fields are preserved.
#[derive(Default)]
struct AnthropicCounts {
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    cache_write_1h: Option<u64>,
}

impl AnthropicCounts {
    fn absorb(&mut self, usage: Option<&Value>) {
        let Some(usage) = usage.and_then(Value::as_object) else {
            return;
        };
        let count = |key| usage.get(key).and_then(Value::as_u64);
        bump(&mut self.input, count("input_tokens"));
        bump(&mut self.output, count("output_tokens"));
        bump(&mut self.cache_read, count("cache_read_input_tokens"));
        bump(&mut self.cache_write, count("cache_creation_input_tokens"));
        let hour = usage
            .get("cache_creation")
            .and_then(|split| split.get("ephemeral_1h_input_tokens"))
            .and_then(Value::as_u64);
        bump(&mut self.cache_write_1h, hour);
    }

    fn to_usage(&self) -> Option<Usage> {
        Usage::from_anthropic(
            self.input?,
            self.output?,
            self.cache_read,
            self.cache_write,
            self.cache_write_1h,
        )
    }
}

fn bump(slot: &mut Option<u64>, fresh: Option<u64>) {
    if let Some(fresh) = fresh {
        *slot = Some(slot.map_or(fresh, |kept| kept.max(fresh)));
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
    let message = super::sealed(
        message,
        Replay::new(Wire::AnthropicMessages, blocks.to_vec()),
    )?;
    // A completed reply without an answer or calls is asked for again: it is
    // `ReasoningOnly` once the seal says what it thought.
    ensure_non_empty(&message)?;

    Ok(message)
}

/// The request body without `extra_body`, which the caller merges, the hash
/// of all it sends, and how many replies' thinking it leaves out.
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
    let mut batch = ToolBatch::default();
    for (index, message) in messages.iter().enumerate() {
        validate_replay(message)?;
        let value = match message.role {
            Role::System => return Err(Error::new("InvalidTranscript")),
            Role::User => {
                let text = message.content.as_deref().unwrap_or_default();
                let files = message.files.iter().map(|file| (String::new(), file));
                Some(json!({"role":"user","content":blocks(text, files, urls)}))
            }
            // Anthropic requires the first message to use the `user` role.
            // A compaction checkpoint is plain text with no tool calls or
            // provider state, so send it as `user`.
            Role::Assistant if message.prompt == Some(Prompt::Checkpoint) => {
                let text = message.content.as_deref().unwrap_or_default();
                let content = blocks(text, std::iter::empty(), urls);
                (!content.is_empty()).then(|| json!({"role":"user","content":content}))
            }
            Role::Assistant => assistant(message, &prefix, &mut unsent, digest)?,
            Role::Tool => {
                let id = tool_id(message.tool_call_id.as_deref().unwrap_or_default(), digest);
                let mut result = json!({"type":"tool_result","tool_use_id":id});
                if let Some(content) = message.content.as_deref().filter(|c| !c.trim().is_empty()) {
                    result["content"] = content.into();
                }
                batch.push_block(result);
                batch.push_files(&id, &message.files);
                None
            }
        };
        if let Some(value) = value {
            prefix.add(&value);
            wired.push(value);
        }
        batch.flush_if_end(messages, index, &mut prefix, &mut wired, |files| {
            blocks("", files, urls)
        });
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
    media_parts(
        "text",
        (!text.trim().is_empty()).then_some(text),
        files.map(|(prefix, file)| (Some(prefix), file)),
        urls,
        |file, url| {
            let data = url.split_once(";base64,").map_or(url, |(_, data)| data);
            let source = json!({"type":"base64","media_type":file.kind().mime(),"data":data});
            match file.kind().pixels() {
                true => json!({"type":"image","source":source}),
                false => json!({"type":"document","source":source,"title":file.filename()}),
            }
        },
    )
}

/// A reply's state is its content blocks, which must say exactly what the
/// message's text and calls say, or after an edit only its thinking.
pub(crate) fn validate_replay(message: &Message) -> Result<()> {
    let edit = |blocks: &[Value]| only_thinking(blocks).then(|| blocks.iter().all(whole));
    super::replays(message, edit, assemble)
}
fn only_thinking(blocks: &[Value]) -> bool {
    blocks.iter().all(thinking)
}
/// The readable thinking of a reply: `None` without thinking blocks, empty
/// when the model showed none of it.
pub(crate) fn summary(replay: &Replay) -> Option<String> {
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
    include!("anthropic/tests_0.rs");
    include!("anthropic/tests_1.rs");

    #[test]
    fn anthropic_counts_updates_monotonically_sanitizes_and_handles_partial_fields() {
        let mut counts = AnthropicCounts::default();
        assert_eq!(counts.to_usage(), None);

        // Non-object and null payloads are ignored.
        counts.absorb(None);
        counts.absorb(Some(&Value::Null));
        counts.absorb(Some(&json!(42)));
        assert_eq!(counts.to_usage(), None);

        // Partial counts without output_tokens yield None.
        counts.absorb(Some(&json!({"input_tokens": 10})));
        assert_eq!(counts.to_usage(), None);

        // First complete frame sets all counts.
        counts.absorb(Some(&json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_read_input_tokens": 200,
            "cache_creation_input_tokens": 30,
            "cache_creation": {"ephemeral_1h_input_tokens": 20}
        })));
        let usage = counts.to_usage().unwrap();
        assert_eq!(usage.prompt_tokens, 240);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.cached_tokens, Some(200));
        assert_eq!(usage.cache_write_tokens, Some(30));
        assert_eq!(usage.cache_write_1h_tokens, Some(20));

        // Lower values are ignored while higher values advance monotonically.
        counts.absorb(Some(&json!({
            "input_tokens": 4,
            "output_tokens": 12,
            "cache_read_input_tokens": 50,
            "cache_creation_input_tokens": 10,
            "cache_creation": {"ephemeral_1h_input_tokens": 15}
        })));
        let usage = counts.to_usage().unwrap();
        assert_eq!(usage.prompt_tokens, 240);
        assert_eq!(usage.completion_tokens, 12);
        assert_eq!(usage.cached_tokens, Some(200));
        assert_eq!(usage.cache_write_tokens, Some(30));
        assert_eq!(usage.cache_write_1h_tokens, Some(20));

        // 1h write breakdown exceeding total write count is dropped by sanitize().
        let mut inconsistent = AnthropicCounts::default();
        inconsistent.absorb(Some(&json!({
            "input_tokens": 10,
            "output_tokens": 2,
            "cache_creation_input_tokens": 5,
            "cache_creation": {"ephemeral_1h_input_tokens": 99}
        })));
        let usage = inconsistent.to_usage().unwrap();
        assert_eq!(usage.prompt_tokens, 15);
        assert_eq!(usage.cache_write_tokens, Some(5));
        assert_eq!(usage.cache_write_1h_tokens, None);

        // Later non-u64 values do not clobber earlier valid counts.
        counts.absorb(Some(&json!({
            "input_tokens": -5,
            "output_tokens": "bad",
            "cache_read_input_tokens": true,
            "cache_creation_input_tokens": null,
            "cache_creation": {"ephemeral_1h_input_tokens": "nope"}
        })));
        let usage = counts.to_usage().unwrap();
        assert_eq!(usage.prompt_tokens, 240);
        assert_eq!(usage.completion_tokens, 12);
        assert_eq!(usage.cached_tokens, Some(200));
        assert_eq!(usage.cache_write_tokens, Some(30));
        assert_eq!(usage.cache_write_1h_tokens, Some(20));

        // Explicit zero cache counts are preserved as Some(0), distinct from absent None.
        let mut zeros = AnthropicCounts::default();
        zeros.absorb(Some(&json!({
            "input_tokens": 10,
            "output_tokens": 3,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "cache_creation": {"ephemeral_1h_input_tokens": 0}
        })));
        let usage = zeros.to_usage().unwrap();
        assert_eq!(usage.cached_tokens, Some(0));
        assert_eq!(usage.cache_write_tokens, Some(0));
        assert_eq!(usage.cache_write_1h_tokens, Some(0));

        let mut absent = AnthropicCounts::default();
        absent.absorb(Some(&json!({"input_tokens": 10, "output_tokens": 3})));
        let usage = absent.to_usage().unwrap();
        assert_eq!(usage.cached_tokens, None);
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.cache_write_1h_tokens, None);

        // Overflowing prompt total returns None instead of panicking.
        let mut overflow = AnthropicCounts::default();
        overflow.absorb(Some(&json!({
            "input_tokens": u64::MAX,
            "output_tokens": 1,
            "cache_read_input_tokens": 1
        })));
        assert_eq!(overflow.to_usage(), None);
    }
}
