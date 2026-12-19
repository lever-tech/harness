use super::{
    Decode, Effort, ITEM_LIMIT, ModelResult, PROVIDER_REFUSAL, Prefix, REPLAY_LIMIT, Reasoning,
    Request, Streamed, Target, ToolBatch, Wire, append, bounded, ensure_non_empty, incomplete,
    media_parts,
};
use crate::{
    conversation::{self, Call, Function, Message, ReasoningField, Replay, Role},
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
use std::collections::HashSet;

#[derive(Default)]
struct Slot {
    call: Call,
    /// Provider-specific data on the call, such as Gemini's thought signature,
    /// kept in `provider_state` rather than on `Call`.
    extra: Option<Value>,
    extra_bytes: usize,
    /// Whether streamed arguments passed `ARGUMENT_LIMIT`.
    long: bool,
}

#[derive(Default)]
pub struct Decoder {
    /// The reasoning trace is recorded with the assistant message and
    /// replayed on later requests.
    out: Streamed,
    /// The field the first reasoning fragment of this stream came in, which is
    /// the one the server reads the text back under.
    reasoning_field: Option<ReasoningField>,
    /// `reasoning_details` with their fragments joined, and the bytes retained
    /// across details and call extras.
    details: Vec<Value>,
    retained: usize,
    /// Tool calls by index, built from fragments.
    calls: Vec<Option<Slot>>,
    /// Where content stands against a leading `<thought>` block, and the
    /// bytes held back that may be part of its tag.
    phase: Phase,
    pending: String,
    finish: Option<String>,
    done: bool,
    usage: Option<Usage>,
    speed: Speed,
}
impl Decode for Decoder {
    const LIMIT: usize = REPLAY_LIMIT;
    fn event(&mut self, event: sse::Event) -> Result<bool> {
        if !matches!(event.name.as_str(), "" | "message") {
            return Err(Error::new("InvalidStream"));
        }
        self.data(&event.data)?;
        Ok(self.done)
    }
    fn terminal(&self) -> bool {
        self.done
    }
    fn rejection(&self) -> Option<Error> {
        match self.finish.as_deref() {
            None | Some("stop" | "tool_calls") => None,
            Some("content_filter") => Some(Error::new(PROVIDER_REFUSAL)),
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
            self.phase as usize,
            usize::from(self.finish.is_some()),
            self.retained,
            0,
        ]
    }
    fn result(&self) -> Result<ModelResult> {
        if let Some(error) = self.rejection() {
            return Err(error);
        }
        if !self.done {
            // Missing [DONE] is retryable only without a semantic rejection.
            return Err(Error::new("IncompleteStream"));
        }
        let mut content = self.out.content.clone();
        let mut reasoning = self.out.reasoning.clone();
        let held = match self.phase {
            Phase::Thought => &mut reasoning,
            _ => &mut content,
        };
        append(held, &self.pending, conversation::TEXT_LIMIT)?;
        let mut message = Message::text(Role::Assistant, content);
        message.reasoning = (!reasoning.is_empty()).then_some(reasoning);

        let mut replaced = Vec::new();
        let mut extras = Vec::new();
        for slot in &self.calls {
            let slot = slot.as_ref().ok_or(Error::new("InvalidToolCall"))?;
            let mut call = slot.call.clone();
            if let Some(why) = conversation::repair(&mut call.function.arguments, slot.long) {
                replaced.push((call.id.clone(), why));
            }
            if let Some(extra) = &slot.extra {
                extras.push((call.id.clone(), extra.clone()));
            }
            message.tool_calls.push(call);
        }

        // A finish that contradicts the calls is the provider's own
        // word: the same request gets it again, so it is final (TRN07).
        // Gemini ends a call's reply with `stop`, which is no contradiction.
        if self.finish.as_deref() == Some("tool_calls") && message.tool_calls.is_empty() {
            return Err(Error::new("InconsistentFinish"));
        }
        conversation::validate_calls(&message.tool_calls)?;
        ensure_non_empty(&message)?;

        let mut output = self.details.clone();
        for (id, extra) in extras {
            output.push(json!({"type": "tool_call", "id": id, "extra_content": extra}));
        }
        // The field is state of its own: a server that names its reasoning
        // text reads it back by that name, and the reply has nothing else to
        // keep when it streamed no details.
        let field = self.reasoning_field.filter(|_| message.reasoning.is_some());
        if !output.is_empty() || field.is_some() {
            if !bounded(&output) {
                return Err(Error::new("ResponseLimit"));
            }
            let mut replay = Replay::new(Wire::ChatCompletions, output);
            replay.reasoning_field = field;
            message.provider_state = Some(replay);
        }
        validate_replay(&message).map_err(|_| Error::new("InvalidResponse"))?;
        Ok(ModelResult {
            message,
            usage: self.usage,
            speed: self.speed,
            replaced,
        })
    }
    fn reasoning_field(&self) -> Option<ReasoningField> {
        self.reasoning_field
    }
}
impl Decoder {
    pub fn new(reasoning: Reasoning) -> Self {
        let phase = match reasoning {
            Reasoning::Gemini => Phase::Start,
            _ => Phase::Answer,
        };
        Self {
            phase,
            ..Self::default()
        }
    }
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
        let root = chunk
            .as_array()
            .and_then(|items| items.first())
            .unwrap_or(&chunk);
        if present(root, "error").is_some() {
            // OpenAI nests the words; some servers send them alone (TRN05);
            // Google wraps the error object in an array.
            self.out.failure = Some(crate::diagnostic::Provider::parse(&chunk));
            return Err(Error::new("ProviderError"));
        }
        if !chunk.is_object() {
            return Err(Error::new("InvalidStream"));
        }
        self.count(&chunk)?;
        // A server asked to report its reading of the prompt says how much
        // it has read; a report it cannot be read from is no progress.
        if let Some(read) = present(&chunk, "prompt_progress")
            .and_then(|progress| progress.get("processed"))
            .and_then(Value::as_u64)
        {
            self.out.read = Some(read);
        }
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
        // A partial or mixed usage object is not a failed reply: the counts
        // it would have said stay as they were, and the output stands.
        let Ok(usage) = Usage::parse(usage) else {
            return Ok(());
        };
        self.usage = Some(match self.usage {
            // Some providers account again: after the frame that ends the reply
            // (OpenCode Go), or on every chunk as a running total (Gemini). The
            // repeat may fill in a breakdown the first frame left out, such as
            // the cache counts, or grow a count; it may not shrink one.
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
        if present(delta, "refusal").is_some_and(|v| v.as_str() != Some("")) {
            return Err(Error::new(PROVIDER_REFUSAL));
        }
        // The legacy `function_call` delta is a shape this wire does not carry.
        if present(delta, "function_call").is_some() {
            return Err(Error::new("UnsupportedResponse"));
        }
        // Reasoning traces are provider extensions the harness displays, records,
        // and replays. They are bounded like content and tolerated, not
        // rejected, so reasoning-capable providers work. The first fragment
        // fixes the name: one reply is streamed under one name.
        if let Some(field) = append_reasoning(&mut self.out.reasoning, delta)? {
            self.reasoning_field.get_or_insert(field);
        }
        self.details(delta)?;
        if let Some(content) = optional(delta, "content")? {
            self.content(content)?;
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
                return Err(incomplete(None));
            }
            // Defer semantic rejection until [DONE] and trailing framing have
            // been read; the following accounting chunk may contain its bill.
            self.finish = Some(reason.into());
        }
        Ok(())
    }
    /// Content, with a leading `<thought>…</thought>` block, as Google streams
    /// its thought summaries, taken as reasoning. A tag split across chunks
    /// waits in `pending`.
    fn content(&mut self, text: &str) -> Result<()> {
        let mut text = std::mem::take(&mut self.pending) + text;
        if self.phase == Phase::Start {
            if let Some(rest) = text.strip_prefix(OPEN) {
                text = rest.into();
                self.phase = Phase::Thought;
            } else if OPEN.starts_with(&text) {
                self.pending = text;
                return Ok(());
            } else {
                self.phase = Phase::Answer;
            }
        }
        if self.phase == Phase::Thought {
            let Some(at) = text.find(CLOSE) else {
                // The longest end that may begin the closing tag.
                let keep = (1..CLOSE.len())
                    .rev()
                    .find(|&n| text.ends_with(&CLOSE[..n]))
                    .unwrap_or(0);
                let thought = &text[..text.len() - keep];
                append(&mut self.out.reasoning, thought, conversation::TEXT_LIMIT)?;
                self.pending = text[thought.len()..].into();
                return Ok(());
            };
            append(
                &mut self.out.reasoning,
                &text[..at],
                conversation::TEXT_LIMIT,
            )?;
            text.drain(..at + CLOSE.len());
            self.phase = Phase::Answer;
        }
        append(&mut self.out.content, &text, conversation::TEXT_LIMIT)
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
            let bytes = json::encode(detail, REPLAY_LIMIT)
                .map_err(|_| Error::new("ResponseLimit"))?
                .len();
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
    /// The slot a fragment belongs to. OpenAI numbers every fragment. Gemini
    /// sends each call whole and without a number: an id already held
    /// continues that call, a new id starts one, and a fragment with neither
    /// continues the last call.
    fn slot(&self, value: &Value) -> Result<usize> {
        if let Some(index) = present(value, "index") {
            return index
                .as_u64()
                .filter(|&n| n < conversation::CALL_LIMIT as u64)
                .map(|n| n as usize)
                .ok_or(Error::new("ToolLimit"));
        }
        let id = optional(value, "id")?.filter(|id| !id.is_empty());
        let held = id.and_then(|id| {
            let same = |slot: &Option<Slot>| slot.as_ref().is_some_and(|s| s.call.id == id);
            self.calls.iter().position(same)
        });
        let index = match (held, id) {
            (Some(index), _) => index,
            (None, Some(_)) => self.calls.len(),
            (None, None) => self
                .calls
                .len()
                .checked_sub(1)
                .ok_or(Error::new("InvalidToolCall"))?,
        };
        if index >= conversation::CALL_LIMIT {
            return Err(Error::new("ToolLimit"));
        }
        Ok(index)
    }
    fn call(&mut self, value: &Value) -> Result<()> {
        if !value.is_object() {
            return Err(Error::new("InvalidToolCall"));
        }
        let index = self.slot(value)?;
        if optional(value, "type")?.is_some_and(|v| v != "function") {
            return Err(Error::new("UnsupportedTool"));
        }
        self.calls
            .resize_with(self.calls.len().max(index + 1), || None);
        let slot = self.calls[index].get_or_insert_default();
        // Some servers repeat the whole id and name on every fragment, so
        // these replace, as OpenAI's own client does; arguments append. Each
        // event is bounded, and `Call::validate` checks the final lengths.
        if let Some(id) = optional(value, "id")?.filter(|id| !id.is_empty()) {
            slot.call.id = id.into();
        }
        // A provider's own data on the call, such as Gemini's thought
        // signature, replaces as the id does and rides in `provider_state`.
        if let Some(extra) = present(value, "extra_content") {
            if !extra.is_object() {
                return Err(Error::new("InvalidToolCall"));
            }
            let bytes = json::encode(extra, REPLAY_LIMIT)
                .map_err(|_| Error::new("ResponseLimit"))?
                .len();
            let used = self.retained.saturating_sub(slot.extra_bytes);
            if bytes > REPLAY_LIMIT - used {
                return Err(Error::new("ResponseLimit"));
            }
            self.retained = used + bytes;
            slot.extra_bytes = bytes;
            slot.extra = Some(extra.clone());
        }
        let Some(function) = present(value, "function") else {
            return Ok(());
        };
        if !function.is_object() {
            return Err(Error::new("InvalidToolCall"));
        }
        let Function { name, arguments } = &mut slot.call.function;
        if let Some(text) = optional(function, "name")?.filter(|name| !name.trim().is_empty()) {
            let first = name.is_empty();
            *name = text.into();
            if first {
                self.out.push_call(text);
            }
        }
        // Arguments past the limit are dropped; `repair` replaces them.
        if let Some(text) = optional(function, "arguments")? {
            self.out.arguments += text.len();
            slot.long |= append(arguments, text, conversation::ARGUMENT_LIMIT).is_err();
        }
        Ok(())
    }
}
const OPEN: &str = "<thought>";
const CLOSE: &str = "</thought>";
/// `Start` only on Gemini, where a reply may begin with a thought block.
#[derive(Clone, Copy, Default, PartialEq)]
enum Phase {
    Start,
    Thought,
    #[default]
    Answer,
}
/// Display-only reasoning carried by provider extensions. The normalized
/// `reasoning`/`reasoning_content` string wins when both forms are present;
/// `reasoning_details` is the fallback for providers that stream only the
/// structured form. Unknown detail kinds (encrypted reasoning) carry no text.
/// Reports the field the text came in, which the reply records so the server
/// reads its own name back; `reasoning_details` alone names no field.
fn append_reasoning(out: &mut String, delta: &Value) -> Result<Option<ReasoningField>> {
    let primary = optional(delta, "reasoning")?.filter(|text| !text.is_empty());
    let secondary = optional(delta, "reasoning_content")?.filter(|text| !text.is_empty());
    let named = primary
        .map(|text| (ReasoningField::Reasoning, text))
        .or_else(|| secondary.map(|text| (ReasoningField::ReasoningContent, text)));
    if let Some((field, text)) = named {
        append(out, text, conversation::TEXT_LIMIT)?;
        return Ok(Some(field));
    }
    let Some(details) = present(delta, "reasoning_details") else {
        return Ok(None);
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
    Ok(None)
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
/// A call's provider data stored in `provider_state`, paired with its call ID.
fn call_extra(item: &Value) -> Option<(&str, &Value)> {
    let fields = item.as_object()?;
    if fields.len() != 3 || fields.get("type").and_then(Value::as_str) != Some("tool_call") {
        return None;
    }
    let id = fields.get("id")?.as_str().filter(|id| !id.is_empty())?;
    let extra = fields.get("extra_content").filter(|v| v.is_object())?;
    Some((id, extra))
}
/// A reply's state on this wire is its `reasoning_details` and per-call
/// `extra_content` items as the stream built them, within the limits of a reply,
/// or the field its reasoning text was streamed in, where that text is all the
/// state there is.
pub(crate) fn validate_replay(message: &Message) -> Result<()> {
    let Some(replay) = &message.provider_state else {
        return Ok(());
    };
    if message.role != Role::Assistant {
        return Err(Error::new("IncompatibleContinuation"));
    }
    let items = &replay.output;
    if items.is_empty() {
        // Without items the field says only the name to send the text under,
        // so it holds while the message still carries that text.
        let said = message
            .reasoning
            .as_deref()
            .is_some_and(|text| !text.is_empty());
        return match replay.reasoning_field.is_some() && said {
            true => Ok(()),
            false => Err(Error::new("IncompatibleContinuation")),
        };
    }
    if !bounded(items) {
        return Err(Error::new("IncompatibleContinuation"));
    }
    let mut seen = HashSet::new();
    for item in items {
        if reasoning_type(item) {
            continue;
        }
        let Some((id, _)) = call_extra(item) else {
            return Err(Error::new("IncompatibleContinuation"));
        };
        let exists = message.tool_calls.iter().any(|call| call.id == id);
        if !exists || !seen.insert(id) {
            return Err(Error::new("IncompatibleContinuation"));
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
        || present(delta, "refusal").is_some_and(|v| v.as_str() != Some(""))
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
/// The key a reply's reasoning text goes back under: the dialect's, unless the
/// reply recorded the field its server streamed the text in and that server is
/// the one this request goes to. A reply to another endpoint or model has lost
/// its state by here (`lib::request`), so it goes under the dialect's name.
fn key(reasoning: Reasoning, state: Option<&Replay>) -> Option<&'static str> {
    let observed = state.and_then(|replay| replay.reasoning_field);
    match reasoning {
        Reasoning::Text => Some(observed.map_or("reasoning", ReasoningField::key)),
        _ => reasoning.field(),
    }
}
/// The request body without `extra_body`, which the caller merges, and the
/// hash of all it sends: the `Prefix` of its reply.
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
    let mut batch = ToolBatch::default();
    let mut unsent = 0;
    for (index, message) in messages.iter().enumerate() {
        let mut value = wire(message, urls);
        // A reply's state — reasoning details and call extras, signatures and
        // all — goes back only after the prefix it came after; else its text,
        // which is all some providers stream, under the name the backend reads
        // it by.
        let state = message.provider_state.as_ref();
        let held = state.filter(|replay| prefix.holds(replay));
        let mut details = Vec::new();
        if let Some(replay) = held {
            for item in &replay.output {
                if reasoning_type(item) {
                    details.push(item.clone());
                } else if let Some((id, extra)) = call_extra(item)
                    && let Some(calls) = value["tool_calls"].as_array_mut()
                    && let Some(call) = calls.iter_mut().find(|c| c["id"] == id)
                {
                    call["extra_content"] = extra.clone();
                }
            }
        }
        let detailed = !details.is_empty();
        let thought = match (detailed, &message.reasoning, key(reasoning, state)) {
            (true, _, _) => {
                value["reasoning_details"] = details.into();
                message.reasoning.as_deref()
            }
            (false, Some(text), Some(field)) => {
                value[field] = text.as_str().into();
                Some(text.as_str())
            }
            (false, _, _) => {
                if held.is_none() && state.is_some_and(|r| r.prefix.is_some()) {
                    unsent += 1;
                }
                None
            }
        };
        // A reply that stopped inside reasoning this server reads no text of
        // leaves nothing to send, and servers refuse an empty assistant turn.
        // Leave its projection out, as an omitted turn never extends the
        // prefix.
        let blank = message.content.as_deref().is_none_or(str::is_empty);
        let empty = message.role == Role::Assistant
            && blank
            && message.tool_calls.is_empty()
            && !detailed
            && thought.is_none();

        if empty {
            continue;
        }

        // A thinking-mode gateway checks every replayed assistant message for
        // the field, so one that carried no reasoning says so with an empty
        // one rather than leaving it out.
        if reasoning == Reasoning::Content && message.role == Role::Assistant {
            value["reasoning_content"] = thought.unwrap_or_default().into();
        }
        prefix.add(&value);
        wired.push(value);
        if message.role == Role::Tool {
            let id = message.tool_call_id.as_deref().unwrap_or_default();
            batch.push_files(id, &message.files);
        }
        batch.flush_if_end(messages, index, &mut prefix, &mut wired, |files| {
            parts("", files, urls)
        });
    }
    let messages = wired;
    let mut request = json!({"model":model,"messages":messages,"stream":true,"stream_options":{"include_usage":true},
        "tools":tools});
    if let Some(count) = max_tokens {
        request["max_tokens"] = count.into();
    }
    // Google withholds the response head while it thinks unless asked for
    // thought summaries, which `reasoning_effort` cannot be combined with.
    if reasoning == Reasoning::Gemini && effort != Some(Effort::Disabled) {
        let mut config = json!({"include_thoughts": true});
        if let Some(level) = effort.and_then(Effort::wire) {
            config["thinking_level"] = level.into();
        }
        request["extra_body"] = json!({"google": {"thinking_config": config}});
    } else if let Some(value) = effort.and_then(Effort::wire) {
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
    } else if message.role == Role::Assistant && message.tool_calls.is_empty() {
        // A reply that stopped inside reasoning has no answer text, but some
        // servers require every assistant message to carry content.
        value["content"] = "".into();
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
    media_parts(
        "text",
        (!text.is_empty()).then_some(text),
        files.map(|(prefix, file)| (Some(prefix), file)),
        urls,
        |file, url| match file.kind().pixels() {
            true => json!({"type":"image_url","image_url":{"url":url}}),
            false => json!({"type":"file","file":{"filename":file.filename(),"file_data":url}}),
        },
    )
}

#[cfg(test)]
mod tests {
    include!("chat/tests_0.rs");
}
