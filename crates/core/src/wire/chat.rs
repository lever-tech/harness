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
            let said = error.as_str().or_else(|| error["message"].as_str());
            self.out.failure = said.map(Into::into);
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
        // and replays on later requests. They are bounded like content and
        // tolerated, not rejected, so reasoning-capable providers work.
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
    /// carries a signature, without which the next request cannot return
    /// it. A `reasoning.` fragment with the index and type of the detail
    /// before it extends that detail: its text joins, and its other fields
    /// replace. Any other `reasoning.` fragment starts a detail. A detail of
    /// another type is skipped: not kept, not sent back.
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
    /// One tool call fragment, appended to the call at its index.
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
    use super::*;
    use crate::conversation::{Status, ToolResult};
    use crate::wire::feed;
    /// A test request, which sends reasoning as most backends read it.
    fn request(to: &Target, tools: Vec<Value>, messages: &[Message]) -> Result<Request> {
        super::request(
            to,
            tools,
            messages,
            &mut Urls::default(),
            lh_testkit::sha256,
        )
    }
    /// The request for `messages` to model `m` with the shell tool.
    fn send(messages: &[Message]) -> Request {
        request(&model(), tool(), messages).unwrap()
    }
    fn model() -> Target<'static> {
        Target {
            model: "m",
            ..Target::default()
        }
    }
    fn body(messages: &[Message]) -> Value {
        send(messages).body
    }
    fn shell(timeout: u32) -> Vec<Value> {
        let prompt = include_str!("../../../config/src/prompts/shell.md");
        vec![conversation::shell_schema(prompt, timeout, &[])]
    }
    fn tool() -> Vec<Value> {
        shell(60)
    }
    fn result(id: &str, text: &str) -> Message {
        Message::tool(id.into(), ToolResult::new(Status::Exited), text.into())
    }
    /// `reply` as the provider gave it to a request of `before`.
    fn after(before: &[Message], mut reply: Message) -> Message {
        if let Some(state) = &mut reply.provider_state {
            state.prefix = send(before).prefix;
        }
        reply
    }
    /// A decoder that read all of `stream`.
    fn fed(stream: &str) -> Decoder {
        let mut decoder = Decoder::default();
        feed(&mut decoder, stream.as_bytes(), 64).unwrap();
        decoder
    }
    /// What `stream` decodes to, or why it does not.
    fn decode(stream: &str) -> Result<ModelResult> {
        let mut decoder = Decoder::default();
        feed(&mut decoder, stream.as_bytes(), 64)?;
        decoder.result()
    }
    /// `events` as a stream that ends with the terminator.
    fn stream(events: &[Value]) -> String {
        lh_testkit::events(events) + "data: [DONE]\n\n"
    }
    #[test]
    fn reasoning_effort_is_encoded_and_default_is_omitted() {
        let message = [Message::text(Role::User, "hi".into())];
        let body = |max_tokens, effort| {
            let to = Target {
                max_tokens,
                effort: Some(effort),
                ..model()
            };
            request(&to, tool(), &message).unwrap().body
        };
        assert_eq!(body(Some(16), Effort::Low)["reasoning_effort"], "low");
        assert_eq!(body(Some(16), Effort::Disabled)["reasoning_effort"], "none");
        let body = body(None, Effort::Default);
        assert!(body.get("reasoning_effort").is_none());
        // No limit is sent unless the profile sets one.
        assert!(body.get("max_tokens").is_none());
    }
    #[test]
    fn files_follow_their_batch_of_calls_in_a_user_message() {
        let file = |sha: char| Media {
            kind: crate::media::Kind::Png,
            bytes: 10,
            width: 1,
            height: 1,
            sha256: sha.to_string().repeat(64),
            name: None,
        };
        let body = |messages: &[Message]| {
            let mut urls = Urls::default();
            urls.insert(file('a').sha256, "data:a".into());
            urls.insert(file('b').sha256, "data:b".into());
            let request = super::request(&model(), tool(), messages, &mut urls, lh_testkit::sha256);
            request.unwrap().body
        };
        let mut user = Message::text(Role::User, "see".into());
        user.files = vec![Media {
            name: Some("x.png".into()),
            ..file('a')
        }];
        let mut calls = Message::text(Role::Assistant, String::new());
        let call = |id: &str| Call::shell(id.into(), "{}".into());
        calls.tool_calls = vec![call("c1"), call("c2")];
        let mut viewed = result("c1", "exit 0");
        viewed.files = vec![file('b')];
        let messages = [user, calls, viewed, result("c2", "exit 0")];
        let body0 = body(&messages);
        let wired = body0["messages"].as_array().unwrap();
        let text = |text: &str| json!({"type":"text","text":text});
        let image = |url: &str| json!({"type":"image_url","image_url":{"url":url}});
        let content = [
            text("see"),
            text("x.png, image/png 1x1, 10 bytes"),
            image("data:a"),
        ];
        assert_eq!(wired[0]["content"], json!(content));
        assert_eq!((wired.len(), &wired[2]["content"]), (5, &json!("exit 0")));
        assert_eq!(wired[3]["role"], "tool");
        let content = [text("call c1: image/png 1x1, 10 bytes"), image("data:b")];
        assert_eq!(wired[4], json!({"role":"user","content":content}));
        // A later reply leaves the bytes before it as they were.
        let more = [
            &messages[..],
            &[Message::text(Role::Assistant, "done".into())],
        ]
        .concat();
        assert_eq!(body(&more)["messages"].as_array().unwrap()[..5], wired[..]);
        // A document goes as a file, named after its stored file.
        let mut documents = messages.to_vec();
        let pdf = Media {
            kind: crate::media::Kind::Pdf,
            width: 0,
            height: 0,
            ..file('b')
        };
        documents[2].files = vec![pdf];
        let filename = format!("media-{}.pdf", "b".repeat(64));
        let content = json!([
            text("call c1: application/pdf, 10 bytes"),
            {"type":"file","file":{"filename":filename,"file_data":"data:b"}}
        ]);
        assert_eq!(body(&documents)["messages"][4]["content"], content);
    }
    #[test]
    fn usage_cache_details_and_repeated_accounting_frames_are_kept() {
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"total_tokens\":110,\"prompt_tokens_details\":{\"cached_tokens\":40,\"cache_write_tokens\":20}}}\n\n",
            "data: [DONE]\n\n",
        );
        let usage = decode(stream).unwrap().usage.unwrap();
        assert_eq!(
            (usage.cached_tokens, usage.cache_write_tokens),
            (Some(40), Some(20))
        );
        // OpenRouter ends with a frame of usage after the one that ends the reply.
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\",\"role\":\"assistant\"},\"finish_reason\":\"stop\",\"native_finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":1,\"total_tokens\":6,\"cost\":0.1}}\n\n",
            "data: [DONE]\n\n",
        );
        let result = decode(stream).unwrap();
        assert_eq!(result.message.content.as_deref(), Some("hello"));
        assert_eq!(result.usage.unwrap().prompt_tokens, 5);
        // OpenCode Go repeats the accounting frame.
        let stream = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"online\",\"reasoning_content\":\"\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\",\"role\":\"assistant\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":36,\"completion_tokens\":30,\"total_tokens\":66,\"completion_tokens_details\":{\"reasoning_tokens\":26}}}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":36,\"completion_tokens\":30,\"total_tokens\":66,\"completion_tokens_details\":{\"reasoning_tokens\":26}}}\n\n",
            "data: [DONE]\n\n",
        );
        let result = decode(stream).unwrap();
        assert_eq!(result.message.content.as_deref(), Some("online"));
        let usage = result.usage.unwrap();
        assert_eq!(
            (usage.prompt_tokens, usage.reasoning_tokens),
            (36, Some(26))
        );
        // OpenCode Go reports the cache breakdown only on the trailing frame,
        // after the frame that ends the reply carried the bare counts: a
        // repeat that only adds detail is kept, and a changed one is a fault.
        let repeat = |prompt: u64, details: Value| {
            let end = json!({"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":2}});
            let repeat = json!({"choices":[],"usage":{"prompt_tokens":prompt,"completion_tokens":2,
                "prompt_tokens_details":details}});
            decode(&self::stream(&[end, repeat]))
        };
        let usage = repeat(10, json!({"cached_tokens":8}))
            .unwrap()
            .usage
            .unwrap();
        assert_eq!((usage.prompt_tokens, usage.cached_tokens), (10, Some(8)));
        assert_eq!(repeat(11, json!({})).unwrap_err().name(), "InvalidStream");
    }
    #[test]
    fn terminal_and_every_split() {
        let stream=b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        for width in 1..=stream.len() {
            let mut d = Decoder::default();
            feed(&mut d, stream, width).unwrap();
            assert_eq!(
                d.result().unwrap().message.content.as_deref(),
                Some("hello")
            );
        }
        let trailing = [&stream[..], b"oops"].concat();
        assert!(feed(&mut Decoder::default(), &trailing, 64).is_err());
        let mut d = Decoder::default();
        feed(&mut d, &stream[..stream.len() - 14], 64).unwrap();
        assert!(d.result().is_err());
    }
    #[test]
    fn calls_that_cannot_be_sent_back_are_repaired_or_retried() {
        let decode = |calls: Value| {
            let event = json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]});
            decode(&stream(&[event]))
        };
        let call = |index: usize, id: &str, name: &str, arguments: &str| json!({"index":index,"id":id,"function":{"name":name,"arguments":arguments}});
        // Arguments that are a JSON object are kept, even if they cannot run.
        let result = decode(json!([
            call(0, "ok", "shell", r#"{"command":"pwd"}"#),
            call(1, "fields", "shell", "{}"),
            call(2, "tool", "edit", r#"{"path":"a"}"#),
            call(3, "json", "shell", r#"{"command":"ls"#),
            call(4, "array", "shell", "[1]"),
        ]))
        .unwrap();
        let arguments: Vec<_> = (result.message.tool_calls.iter())
            .map(|c| c.function.arguments.as_str())
            .collect();
        assert_eq!(
            arguments,
            [r#"{"command":"pwd"}"#, "{}", r#"{"path":"a"}"#, "{}", "{}"]
        );
        let ids: Vec<_> = result.replaced.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["json", "array"]);
        assert_eq!(
            result.replaced[0].1,
            "the arguments are not valid JSON (EOF while parsing a string at line 1 column 14), \
             so they were replaced with {}. They were: \"{\\\"command\\\":\\\"ls\""
        );
        let why = &result.replaced[1].1;
        assert!(why.starts_with("the arguments are not a JSON object,"));
        // Arguments past the limit are dropped as they stream.
        let long = "x".repeat(conversation::ARGUMENT_LIMIT);
        let more = json!({"index":0,"function":{"arguments":"y"}});
        let result = decode(json!([call(0, "long", "shell", &long), more])).unwrap();
        assert_eq!(result.message.tool_calls[0].function.arguments, "{}");
        let why = &result.replaced[0].1;
        assert!(why.starts_with("the arguments passed 64 KiB,"));
        assert!(why.ends_with(&format!("They began: \"{}\"", "x".repeat(256))));
        // Fragments may repeat the whole id and name; arguments add up.
        let calls = json!([
            call(0, "c", "shell", r#"{"command""#),
            call(0, "c", "shell", r#":"pwd"}"#),
            {"index":0,"id":"","function":{"name":"","arguments":""}},
        ]);
        let result = decode(calls).unwrap();
        let (got, function) = (
            &result.message.tool_calls[0],
            &result.message.tool_calls[0].function,
        );
        let got = (
            got.id.as_str(),
            function.name.as_str(),
            function.arguments.as_str(),
        );
        assert_eq!(got, ("c", "shell", r#"{"command":"pwd"}"#));
        // A call without a usable ID, or one too many, cannot be answered.
        let args = r#"{"command":"pwd"}"#;
        for (calls, error) in [
            (json!([call(0, "", "shell", args)]), "InvalidToolCall"),
            (json!([call(0, "a", "", args)]), "InvalidToolCall"),
            (json!([call(0, "a", "she ll", args)]), "InvalidToolCall"),
            (
                json!([call(0, &"a".repeat(257), "shell", args)]),
                "InvalidToolCall",
            ),
            (
                json!([call(0, "a", "shell", args), call(1, "a", "shell", args)]),
                "DuplicateToolCall",
            ),
            (
                json!([call(conversation::CALL_LIMIT, "a", "shell", args)]),
                "ToolLimit",
            ),
        ] {
            assert_eq!(decode(calls).unwrap_err().name(), error);
        }
    }
    #[test]
    fn a_bare_terminator_without_choices_is_a_truncation() {
        // OpenCode Go can end a failed stream with a terminator frame that
        // carries no choices and no accounting. Nothing was appended, so it
        // is a truncated reply the caller retries, not a protocol fault.
        let half =
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"half\"}}]}\n\n";
        for end in [
            r#"{"choices":[],"usage":null}"#,
            r#"{"choices":[]}"#,
            r#"{"usage":null}"#,
        ] {
            let decoder = fed(&format!("{half}data: {end}\n\n"));
            assert_eq!(
                decoder.result().unwrap_err().name(),
                "IncompleteStream",
                "{end}"
            );
        }
    }
    #[test]
    fn llama_cpp_timings_and_streamed_bytes_are_kept() {
        let d = fed(concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"hm\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\",\"tool_calls\":[{\"index\":0,\"id\":\"c\",\"type\":\"function\",\"function\":{\"name\":\"shell\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1000,\"completion_tokens\":9},\"timings\":{\"cache_n\":900,\"prompt_n\":100,\"prompt_ms\":125.2,\"predicted_n\":9,\"predicted_ms\":200.0}}\n\n",
            "data: [DONE]\n\n",
        ));
        assert_eq!(d.streamed(), (4, 2), "text and arguments, then reasoning");
        let speed = d.result().unwrap().speed;
        assert_eq!(speed.encode.map(|r| (r.tokens, r.ms)), Some((100, 125)));
        assert_eq!(speed.decode.map(|r| (r.tokens, r.ms)), Some((9, 200)));
    }
    /// OpenCode's gateway refuses a replayed assistant message under its
    /// thinking mode unless it carries `reasoning_content`, empty or not, and
    /// ignores the `reasoning` every other chat backend reads.
    #[test]
    fn a_thinking_mode_backend_gets_its_reasoning_field_on_every_reply() {
        let mut thought = decode(concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"half\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ))
        .unwrap()
        .message;
        thought.provider_state = None;
        let mut calls = Message::text(Role::Assistant, String::new());
        calls.tool_calls = vec![Call::shell("c".into(), r#"{"command":"ls"}"#.into())];
        // A reply that streamed no thinking at all, followed by the user's
        // next prompt: the field goes back empty rather than absent.
        let history = [
            Message::text(Role::User, "look".into()),
            thought,
            calls,
            result("c", "out"),
            Message::text(Role::User, "go on".into()),
        ];
        let body = |reasoning| {
            let to = Target {
                reasoning,
                ..model()
            };
            request(&to, tool(), &history).unwrap().body
        };
        let content = body(Reasoning::Content);
        let messages = &content["messages"];
        assert_eq!(messages[1]["reasoning_content"], "half");
        assert!(messages[1].get("reasoning").is_none());
        assert_eq!(messages[2]["reasoning_content"], "");
        // Every other backend gets the field it streams, and only when there
        // is thinking to replay.
        let text = body(Reasoning::Text);
        let messages = &text["messages"];
        assert_eq!(messages[1]["reasoning"], "half");
        assert!(messages[1].get("reasoning_content").is_none());
        assert!(messages[2].get("reasoning").is_none());
        // Nothing else in the request moves: only the reasoning field differs.
        let (mut before, mut after) = (content.clone(), text.clone());
        for body in [&mut before, &mut after] {
            body.as_object_mut().unwrap().remove("messages");
        }
        assert_eq!(before, after);
    }
    #[test]
    fn reasoning_deltas_are_stored_and_replayed() {
        let d = fed(concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"think\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"think\"}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"ing\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.summary\",\"summary\":\" more\"},{\"type\":\"reasoning.encrypted\",\"data\":\"opaque\"}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ));
        let result = d.result().unwrap();
        assert_eq!(d.shown().1, "thinking more");
        assert_eq!(result.message.content.as_deref(), Some("answer"));
        assert_eq!(result.message.reasoning.as_deref(), Some("thinking more"));
        let to = Target {
            max_tokens: Some(16),
            ..model()
        };
        let replayed = [after(&[], result.message.clone())];
        let sent = request(&to, tool(), &replayed).unwrap().body;
        // The details go back in place of the text; without them, the text.
        let details = json!([
            {"type":"reasoning.text","text":"think"},
            {"type":"reasoning.summary","summary":" more"},
            {"type":"reasoning.encrypted","data":"opaque"},
        ]);
        assert_eq!(sent["messages"][0]["reasoning_details"], details);
        assert!(sent["messages"][0].get("reasoning").is_none());
        // Details that came after another prefix do not go; the text does.
        let mut text = result.message;
        let elsewhere = body(std::slice::from_ref(&text));
        text.provider_state = None;
        for body in [elsewhere, body(&[text])] {
            let sent = &body["messages"][0];
            assert!(sent.get("reasoning_details").is_none());
            assert_eq!(sent["reasoning"], "thinking more");
        }
    }
    /// OpenRouter streams Claude's thinking in fragments of one detail and
    /// sends its signature last.
    fn openrouter(details: &[Value]) -> String {
        let delta = |details: &Value| json!({"choices":[{"index":0,"delta":{"reasoning_details":[details]}}]});
        let mut events: Vec<_> = details.iter().map(delta).collect();
        let call = json!({"index":0,"id":"c","type":"function","function":{"name":"shell","arguments":"{}"}});
        events.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[call],"reasoning_details":[]},"finish_reason":"tool_calls"}]}));
        stream(&events)
    }
    #[test]
    fn reasoning_details_are_joined_by_index_and_sent_back_with_their_signature() {
        let text = |text: &str, index: u64| json!({"type":"reasoning.text","text":text,"signature":null,"format":"anthropic-claude-v1","index":index});
        let signed = |index: u64| json!({"type":"reasoning.text","signature":"c2ln","format":"anthropic-claude-v1","index":index});
        let encrypted = json!({"type":"reasoning.encrypted","data":"b3Bh","format":"anthropic-claude-v1","index":1});
        let stream = openrouter(&[
            text("Let ", 0),
            text("me see.", 0),
            signed(0),
            encrypted.clone(),
            text("Again.", 2),
            signed(2),
        ]);
        let joined = |text: &str, index: u64| json!({"type":"reasoning.text","text":text,"signature":"c2ln","format":"anthropic-claude-v1","index":index});
        let details = vec![joined("Let me see.", 0), encrypted, joined("Again.", 2)];
        for width in [1, 7, 64, 4096] {
            let mut d = Decoder::default();
            feed(&mut d, stream.as_bytes(), width).unwrap();
            assert_eq!(d.shown().1, "Let me see.Again.");
            let message = d.result().unwrap().message;
            let state = Some(Replay::new(Wire::ChatCompletions, details.clone()));
            assert_eq!(message.provider_state, state);
            let message = after(&[], message);
            // The reply goes back as it came, and later requests extend it.
            let first = body(std::slice::from_ref(&message));
            let second = body(&[message, result("c", "exit 0")]);
            assert_eq!(first["messages"][0]["reasoning_details"], json!(details));
            assert_eq!(second["messages"][0], first["messages"][0]);
        }
    }
    #[test]
    fn reasoning_details_are_bounded_and_typed() {
        let decode = |details: Vec<Value>| {
            let mut d = Decoder::default();
            feed(&mut d, openrouter(&details).as_bytes(), 4096)?;
            d.result()
        };
        let output = |details| {
            decode(details)
                .unwrap()
                .message
                .provider_state
                .unwrap()
                .output
        };
        let encrypted = |index: usize, data: &str| json!({"type":"reasoning.encrypted","data":data,"index":index});
        // As many details as a reply may hold, and no more.
        let most: Vec<_> = (0..ITEM_LIMIT).map(|i| encrypted(i, "x")).collect();
        assert_eq!(output(most.clone()).len(), ITEM_LIMIT);
        let more = [most, vec![encrypted(ITEM_LIMIT, "x")]].concat();
        assert_eq!(decode(more).unwrap_err().name(), "ResponseLimit");
        // Fragments of one detail count all their bytes.
        let piece = "x".repeat(250_000);
        let fragments = (0..9).map(|_| encrypted(0, &piece)).collect();
        assert_eq!(decode(fragments).unwrap_err().name(), "ResponseLimit");
        let output8 = output((0..8).map(|_| encrypted(0, &piece)).collect());
        assert_eq!(output8[0]["data"].as_str().unwrap().len(), 8 * piece.len());
        // Details of another type, or with none, are skipped, as their text is.
        for detail in [json!({"text":"a"}), json!({"type":"thinking","text":"a"})] {
            assert_eq!(decode(vec![detail]).unwrap().message.provider_state, None);
        }
        let other = json!({"type":"other","index":0});
        assert_eq!(output(vec![encrypted(0, "a"), other]), [encrypted(0, "a")]);
        // A fragment that is not an object is not a detail at all.
        assert_eq!(
            decode(vec![json!("a")]).unwrap_err().name(),
            "InvalidResponse"
        );
        // A fragment joins the detail with its index and type, and no other.
        let fragment = json!({"type":"reasoning.encrypted","signature":"s","index":0});
        let joined = json!({"type":"reasoning.encrypted","data":"a","signature":"s","index":0});
        assert_eq!(output(vec![encrypted(0, "a"), fragment]), [joined]);
        let text = json!({"type":"reasoning.text","text":"b","index":0});
        assert_eq!(
            output(vec![encrypted(0, "a"), text.clone()]),
            [encrypted(0, "a"), text]
        );
    }
    #[test]
    fn details_go_back_only_after_the_prefix_they_came_after() {
        let reply = |n: usize, call: bool| {
            let mut reply = Message::text(Role::Assistant, format!("reply {n}"));
            reply.reasoning = Some("t".into());
            let detail = json!({"type":"reasoning.text","text":"t","signature":format!("s{n}")});
            reply.provider_state = Some(Replay::new(Wire::ChatCompletions, vec![detail]));
            if call {
                reply.tool_calls = vec![Call::shell(format!("c{n}"), "{}".into())];
            }
            reply
        };
        // Each reply records the prefix of the request it answered.
        let mut messages = vec![
            Message::text(Role::System, "rules".into()),
            Message::text(Role::User, "go".into()),
        ];
        messages.push(after(&messages, reply(1, true)));
        messages.push(result("c1", "exit 0"));
        messages.push(after(&messages, reply(2, false)));
        // Which replies a request sends with their details; the others go
        // with their text instead.
        let sent = |messages: &[Message], tools: Vec<Value>| -> Vec<bool> {
            let body = request(&model(), tools, messages).unwrap().body;
            let replies = body["messages"].as_array().unwrap().iter();
            (replies.filter(|m| m["role"] == "assistant"))
                .map(|m| {
                    let details = m.get("reasoning_details").is_some();
                    assert_eq!(m.get("reasoning").is_some(), !details, "{m}");
                    details
                })
                .collect()
        };
        assert_eq!(sent(&messages, tool()), [true, true]);
        let mut next = messages.clone();
        next.push(Message::text(Role::User, "more".into()));
        assert_eq!(sent(&next, tool()), [true, true]);
        // New instructions or tools, or an edit before both, stop both.
        let changed = |n: usize, message: Message| {
            let mut changed = messages.clone();
            changed[n] = message;
            changed
        };
        let rules = changed(0, Message::text(Role::System, "new rules".into()));
        assert_eq!(sent(&rules, tool()), [false, false]);
        assert_eq!(sent(&messages, shell(61)), [false, false]);
        let edited = changed(1, Message::text(Role::User, "go on".into()));
        assert_eq!(sent(&edited, tool()), [false, false]);
        // An edit between them stops only the later one.
        let mut between = changed(3, result("c1", "edited"));
        assert_eq!(sent(&between, tool()), [true, false]);
        // The request counts the replies it sends with neither.
        let unsent = |messages: &[Message]| send(messages).unsent;
        assert_eq!([&messages, &rules, &between].map(|m| unsent(m)), [0, 0, 0]);
        between[4].reasoning = None;
        assert_eq!(unsent(&between), 1);
        // A compaction keeps the summary after its prompt alone: it no
        // longer has the prefix it came after.
        let prompt = Message::text(Role::User, "Summarize.".into());
        let before = [&messages[..], std::slice::from_ref(&prompt)].concat();
        let summary = after(&before, reply(3, false));
        assert_eq!(
            sent(&[messages[0].clone(), prompt, summary], tool()),
            [false]
        );
        // A reply after the change came after the new prefix: it goes back.
        let mut edited = edited;
        edited.push(Message::text(Role::User, "more".into()));
        edited.push(after(&edited, reply(4, false)));
        assert_eq!(sent(&edited, tool()), [false, false, true]);
    }
    #[test]
    fn a_recorded_reply_state_must_be_reasoning_details() {
        let reply = |output: Vec<Value>| {
            let mut message = Message::text(Role::Assistant, "hi".into());
            message.provider_state = Some(Replay::new(Wire::ChatCompletions, output));
            message
        };
        let detail = json!({"type":"reasoning.text","text":"t","signature":"s"});
        assert!(validate_replay(&reply(vec![detail.clone()])).is_ok());
        let mut user = reply(vec![detail.clone()]);
        user.role = Role::User;
        let responses = json!({"type":"reasoning","id":"rs","summary":[]});
        let long = json!({"type":"reasoning.encrypted","data":"x".repeat(REPLAY_LIMIT)});
        for message in [
            user,
            reply(Vec::new()),
            reply(vec![responses]),
            reply(vec![detail; ITEM_LIMIT + 1]),
            reply(vec![long]),
        ] {
            let error = validate_replay(&message).unwrap_err();
            assert_eq!(error.name(), "IncompatibleContinuation");
            let sent = request(&model(), tool(), &[message]);
            assert_eq!(sent.unwrap_err().name(), "IncompatibleContinuation");
        }
    }
    #[test]
    fn a_semantic_finish_and_a_refusal_are_replies_the_provider_ended() {
        // Both names must be final: the same request gets the same reply.
        let length = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"cut\"},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let cut = length.strip_suffix("data: [DONE]\n\n").unwrap();
        for (stream, terminal) in [(cut, false), (length, true)] {
            let d = fed(stream);
            assert_eq!(d.terminal(), terminal);
            assert_eq!(d.result().unwrap_err().name(), "IncompleteResponse");
        }
        let refusal = "data: {\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"no\"}}]}\n\n";
        assert_eq!(decode(refusal).unwrap_err().name(), "ProviderRefusal");
    }
    #[test]
    fn output_after_terminal_event_is_rejected_but_empty_accounting_is_kept() {
        let rejected = json!([
            {"content":"b"}, {"tool_calls":[]}, {"reasoning":"late thought"},
            {"reasoning_content":"late thought"},
            {"reasoning_details":[{"type":"reasoning.encrypted","data":"opaque","index":0}]},
            {"refusal":"no"}, {"function_call":{"name":"shell","arguments":"{}"}},
        ]);
        let accepted = json!([
            {"content":"","role":"assistant"}, {"content":null},
            {"refusal":null,"function_call":null},
            {"reasoning":null,"reasoning_content":null,"reasoning_details":null},
            {"reasoning":"","reasoning_content":"","reasoning_details":[]},
        ]);
        let cases = [(rejected, false), (accepted, true)];
        for (deltas, accepted) in cases {
            for delta in deltas.as_array().unwrap() {
                let terminal =
                    json!({"choices":[{"index":0,"delta":{"content":"a"},"finish_reason":"stop"}]});
                let accounting = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"stop","native_finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":1}});
                let result = decode(&stream(&[terminal, accounting]));
                if accepted {
                    let result = result.unwrap();
                    assert_eq!(result.message.content.as_deref(), Some("a"));
                    assert_eq!(result.usage.unwrap().prompt_tokens, 5);
                } else {
                    assert_eq!(result.unwrap_err().name(), "InvalidStream", "{delta}");
                }
            }
        }
    }

    #[test]
    fn blank_completed_replies_are_empty_even_with_reasoning() {
        for text in ["", " \n"] {
            for reasoning in ["", "only thinking"] {
                let chunk = json!({"choices":[{"index":0,"delta":{"content":text,"reasoning":reasoning},"finish_reason":"stop"}]});
                assert_eq!(
                    fed(&stream(&[chunk])).result().unwrap_err().name(),
                    "EmptyResponse"
                );
            }
        }
    }
    #[test]
    fn a_streamed_error_keeps_its_words_nested_or_alone() {
        for error in [json!({"message": "overloaded"}), json!("overloaded")] {
            let body = format!("data: {}\n\n", json!({"error": error}));
            let mut decoder = Decoder::default();
            let result = crate::wire::decode(&mut decoder, body.as_bytes(), &mut |_, _| Ok(()));
            assert_eq!(result.unwrap_err().name(), "ProviderError");
            assert_eq!(decoder.failure(), Some("overloaded"));
        }
    }
}
