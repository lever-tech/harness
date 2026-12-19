//! Plain-text rendering and parsing of a session's active context for `$EDITOR`.
//!
//! Each block starts with a colon fence header:
//!   `::: <kind> [tool_name] [@source] [{json_args}] [-- info]`
//! The fence lengthens (`::::`, …) whenever any block body contains a line
//! matching the fence. Unchanged messages round-trip to `Entry::Keep(Source)`
//! so prompt caches, attachments, and provider replay seals stay intact.
use crate::record::{Entry, Seq, Source};
use lh_core::conversation::{
    Assistant, Call, CallKind, End, Function, Message, ToolMessage, ToolResult, Transcript, User,
};
use lh_core::tool::Builtin;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};

/// Maximum UTF-8 bytes accepted back from an editor.
pub const LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    User,
    Note,
    Checkpoint,
    Reasoning,
    Assistant,
    Call,
    Result,
}

const KINDS: [(&str, Kind); 7] = [
    ("user", Kind::User),
    ("note", Kind::Note),
    ("checkpoint", Kind::Checkpoint),
    ("reasoning", Kind::Reasoning),
    ("assistant", Kind::Assistant),
    ("call", Kind::Call),
    ("result", Kind::Result),
];

impl Kind {
    fn name(self) -> &'static str {
        KINDS
            .iter()
            .find(|(_, kind)| *kind == self)
            .map(|(name, _)| *name)
            .unwrap_or("unknown")
    }

    /// Ordering of blocks belonging to one assistant reply.
    fn rank(self) -> Option<u8> {
        match self {
            Self::Reasoning => Some(0),
            Self::Assistant => Some(1),
            Self::Call => Some(2),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq)]
struct Block {
    kind: Kind,
    tool: Option<String>,
    source: Option<Source>,
    args: Map<String, Value>,
    text: String,
    files: Vec<String>,
    line: usize,
}

impl Block {
    fn new(kind: Kind, source: Source, text: &str) -> Self {
        Self {
            kind,
            tool: None,
            source: Some(source),
            args: Map::new(),
            text: text.to_owned(),
            files: Vec::new(),
            line: 0,
        }
    }

    /// Equal aside from source tag, line number, and trailing whitespace.
    fn same(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.tool == other.tool
            && self.args == other.args
            && self.files == other.files
            && norm(&self.text) == norm(&other.text)
    }
}

/// Normalize line endings and trailing whitespace so editor formatting quirks
/// do not invalidate prompt-cache prefix reuse.
fn norm(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    lines.join("\n").trim_matches('\n').to_owned()
}

/// Format a stable `Source` as `@seq` or `@seq.entry`.
fn format_source(source: Source) -> String {
    match source.entry {
        0 => format!("@{}", source.seq),
        entry => format!("@{}.{entry}", source.seq),
    }
}

/// Parse `@seq` or `@seq.entry`.
fn parse_source(word: &str) -> Option<Source> {
    let rest = word.strip_prefix('@')?;
    if let Some((seq, entry)) = rest.split_once('.') {
        let seq: Seq = seq.parse().ok()?;
        let entry: u32 = entry.parse().ok()?;
        (entry > 0).then_some(Source { seq, entry })
    } else {
        let seq: Seq = rest.parse().ok()?;
        Some(Source { seq, entry: 0 })
    }
}

/// The rendered file labels for a message, in order.
fn block_files(message: &Message) -> Vec<String> {
    message
        .files()
        .iter()
        .map(|file| file.called().to_owned())
        .collect()
}

/// Resolves the edited `-- files:` list against `original.files`, allowing
/// attachments to be kept or stripped but never invented.
fn resolve_files(
    line: usize,
    requested: &[String],
    original: Option<&[lh_core::media::Media]>,
) -> Result<Vec<lh_core::media::Media>, String> {
    if requested.is_empty() {
        return Ok(Vec::new());
    }
    let Some(orig) = original else {
        return Err(format!(
            "line {line}: cannot add file {:?} in edit",
            requested[0]
        ));
    };
    let mut available: Vec<Option<&lh_core::media::Media>> = orig.iter().map(Some).collect();
    let mut kept = Vec::with_capacity(requested.len());
    for wanted in requested {
        let Some(slot) = available
            .iter_mut()
            .find(|entry| entry.is_some_and(|file| file.called() == wanted.as_str()))
        else {
            return Err(format!(
                "line {line}: unknown file {wanted:?}; files can be removed but not added in edit"
            ));
        };
        kept.push(slot.take().expect("matched Some").clone());
    }
    Ok(kept)
}

/// Body key pulled out of a tool call's JSON arguments for natural editing.
fn body_key(tool: &str) -> Option<&'static str> {
    match Builtin::named(tool) {
        Some(Builtin::Mcp) => None,
        Some(Builtin::Agent) => Some("prompt"),
        None => Some("command"),
    }
}

/// Render one call into a `Kind::Call` block.
fn call_block(source: Source, call: &Call) -> Block {
    let tool = call.function.name.clone();
    let mut block = Block {
        tool: Some(tool.clone()),
        ..Block::new(Kind::Call, source, "")
    };

    if let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&call.function.arguments) {
        if let Some(key) = body_key(&tool)
            && let Some(Value::String(body)) = map.get(key).cloned()
        {
            map.remove(key);
            block.args = map;
            block.text = body;
            return block;
        }
        block.text = serde_json::to_string_pretty(&Value::Object(map))
            .unwrap_or_else(|_| call.function.arguments.clone());
        return block;
    }

    block.text = call.function.arguments.clone();
    block
}

/// Render one `(Source, Message)` slot into one or more editor blocks.
fn message_blocks(source: Source, message: &Message) -> Vec<Block> {
    let files = block_files(message);

    match message {
        Message::System(_) => Vec::new(),

        Message::User(user) => vec![Block {
            files,
            ..Block::new(Kind::User, source, &user.content)
        }],

        Message::Note(text) => vec![Block::new(Kind::Note, source, text)],

        Message::Tool(tool) => vec![Block {
            files,
            ..Block::new(Kind::Result, source, &tool.content)
        }],

        Message::Checkpoint(text) => vec![Block::new(Kind::Checkpoint, source, text)],

        Message::Assistant(reply) => {
            let content = reply.content.as_deref().unwrap_or("");
            let mut blocks = Vec::new();
            if let Some(reasoning) = &reply.reasoning {
                blocks.push(Block::new(Kind::Reasoning, source, reasoning));
            }
            if !content.is_empty() {
                blocks.push(Block::new(Kind::Assistant, source, content));
            }
            for call in &reply.tool_calls {
                blocks.push(call_block(source, call));
            }
            if blocks.is_empty() {
                blocks.push(Block::new(Kind::Assistant, source, ""));
            }
            for block in &mut blocks[1..] {
                block.source = None;
            }
            blocks
        }
    }
}

/// Render the active context slots into plain text for `$EDITOR`.
pub fn render(slots: &[(Source, Message)]) -> String {
    let all: Vec<Block> = slots
        .iter()
        .flat_map(|(source, message)| message_blocks(*source, message))
        .collect();

    let mut fence = ":::".to_owned();
    while all
        .iter()
        .any(|block| block.text.lines().any(|line| is_marker(line, &fence)))
    {
        fence.push(':');
    }

    let mut out = String::new();
    for block in &all {
        out.push_str(&fence);
        out.push(' ');
        out.push_str(block.kind.name());
        if let Some(tool) = &block.tool {
            out.push(' ');
            out.push_str(tool);
        }
        if let Some(source) = block.source {
            out.push(' ');
            out.push_str(&format_source(source));
        }
        if !block.args.is_empty() {
            out.push(' ');
            out.push_str(&Value::Object(block.args.clone()).to_string());
        }
        if !block.files.is_empty() {
            out.push_str(" -- files: ");
            out.push_str(&block.files.join(", "));
        }
        out.push('\n');
        if !block.text.is_empty() {
            out.push_str(block.text.trim_end_matches('\n'));
            out.push('\n');
        }
        out.push('\n');
    }

    out
}

/// The text from the first fence line onward, stripping any comment/error preamble.
pub fn body(text: &str) -> Option<&str> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if detect_fence(line.trim_end_matches(['\r', '\n'])).is_some() {
            return Some(&text[offset..]);
        }
        offset += line.len();
    }
    None
}

/// What the user produced in `$EDITOR`.
#[derive(Debug, PartialEq)]
pub struct ParsedEdit {
    /// New context entries, or `None` when nothing changed.
    pub entries: Option<Vec<Entry>>,
    pub changed: usize,
    pub added: usize,
    pub removed: usize,
}

impl ParsedEdit {
    /// Human-readable one-line summary for a toast or CLI output.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.changed > 0 {
            parts.push(format!("{} changed", self.changed));
        }
        if self.added > 0 {
            parts.push(format!("{} added", self.added));
        }
        if self.removed > 0 {
            parts.push(format!("{} removed", self.removed));
        }
        if parts.is_empty() {
            "reordered".into()
        } else {
            parts.join(", ")
        }
    }
}

/// Parse edited text back against the original context `slots`.
/// Errors are plain sentences suitable for prepending above the first fence.
pub fn parse(text: &str, slots: &[(Source, Message)]) -> Result<ParsedEdit, String> {
    if text.len() > LIMIT {
        return Err(format!("edited text exceeds {LIMIT} bytes"));
    }

    let blocks = split(text)?;
    let by_source: HashMap<Source, &Message> = slots
        .iter()
        .map(|(source, message)| (*source, message))
        .collect();
    let ids: HashSet<String> = slots
        .iter()
        .flat_map(|(_, message)| message.tool_calls().iter().map(|call| call.id.clone()))
        .collect();

    let mut builder = Builder {
        by_source,
        ids,
        pending: VecDeque::new(),
        seen: HashSet::new(),
        changed: 0,
        added: 0,
    };

    let mut entries = Vec::new();
    let mut messages = Vec::new();
    let mut start = 0;
    while start < blocks.len() {
        let mut end = start + 1;
        while end < blocks.len() && joins(&blocks[start], &blocks[end - 1], &blocks[end]) {
            end += 1;
        }
        let (entry, message) = builder.build(&blocks[start..end])?;
        entries.push(entry);
        messages.push(message);
        start = end;
    }

    if !builder.pending.is_empty() {
        return Err("the last call block has no result".into());
    }
    if entries.is_empty() {
        return Err("the conversation cannot be empty".into());
    }

    Transcript::sendable(messages.iter()).map_err(|error| {
        format!(
            "invalid message order ({}): ensure every call has a matching result",
            error.name()
        )
    })?;

    let removed = slots
        .iter()
        .filter(|(source, _)| !builder.seen.contains(source))
        .count();

    let unchanged_all = entries.len() == slots.len()
        && entries
            .iter()
            .zip(slots)
            .all(|(entry, (source, _))| matches!(entry, Entry::Keep(kept) if kept == source));

    Ok(ParsedEdit {
        entries: (!unchanged_all).then_some(entries),
        changed: builder.changed,
        added: builder.added,
        removed,
    })
}

fn is_marker(line: &str, fence: &str) -> bool {
    line.strip_prefix(fence)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

fn detect_fence(line: &str) -> Option<&str> {
    let colons = line.len() - line.trim_start_matches(':').len();
    let rest = &line[colons..];
    (colons >= 3 && (rest.is_empty() || rest.starts_with(' '))).then_some(&line[..colons])
}

fn split(text: &str) -> Result<Vec<Block>, String> {
    let mut lines = text.lines().enumerate();
    let Some((first, header, fence)) = lines
        .by_ref()
        .find_map(|(index, line)| detect_fence(line).map(|fence| (index, line, fence)))
    else {
        return Err("no blocks found".into());
    };

    let mut blocks = vec![parse_header(first + 1, &header[fence.len()..])?];
    let mut body_lines = Vec::new();
    for (index, line) in lines {
        if is_marker(line, fence) {
            blocks.last_mut().unwrap().text = body_lines.join("\n").trim_matches('\n').to_owned();
            body_lines.clear();
            blocks.push(parse_header(index + 1, &line[fence.len()..])?);
        } else {
            body_lines.push(line);
        }
    }
    blocks.last_mut().unwrap().text = body_lines.join("\n").trim_matches('\n').to_owned();
    Ok(blocks)
}

fn parse_header(line: usize, rest: &str) -> Result<Block, String> {
    let fail = |message: String| Err(format!("line {line}: {message}"));
    let (name, mut rest) = next_word(rest);
    let Some(&(_, kind)) = KINDS.iter().find(|(candidate, _)| *candidate == name) else {
        return match name {
            "" | "--" => fail("a block needs a kind".into()),
            _ => fail(format!("unknown block kind {name:?}")),
        };
    };

    let mut tool = None;
    if kind == Kind::Call {
        let (tool_name, after) = next_word(rest);
        if tool_name.is_empty()
            || tool_name == "--"
            || tool_name.starts_with('@')
            || tool_name.starts_with('{')
        {
            return fail("a call block needs a tool name".into());
        }
        tool = Some(tool_name.to_owned());
        rest = after;
    }

    let mut source = None;
    let (maybe_source, after) = next_word(rest);
    if maybe_source.starts_with('@') {
        let Some(parsed) = parse_source(maybe_source) else {
            return fail(format!("{maybe_source:?} is not a valid message reference"));
        };
        source = Some(parsed);
        rest = after;
    }

    let mut args = Map::new();
    if rest.starts_with('{') {
        let mut values = serde_json::Deserializer::from_str(rest).into_iter();
        match values.next() {
            Some(Ok(object)) if kind == Kind::Call => args = object,
            Some(Ok(_)) => return fail("only a call block takes JSON arguments".into()),
            _ => return fail("header arguments are not a JSON object".into()),
        }
        rest = rest[values.byte_offset()..].trim_start();
    }

    let mut files = Vec::new();
    if let Some(comment) = rest.strip_prefix("-- ") {
        let comment = comment.trim();
        if let Some(list) = comment.strip_prefix("files:") {
            if !matches!(kind, Kind::User | Kind::Result) {
                return fail("only user and result blocks can carry files".into());
            }
            files = list
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect();
        }
    } else if !(rest.is_empty() || rest == "--") {
        return fail(format!(
            "{:?} does not belong in the header",
            next_word(rest).0
        ));
    }

    Ok(Block {
        kind,
        tool,
        source,
        args,
        text: String::new(),
        files,
        line,
    })
}

fn next_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    let (word, rest) = text.split_once(' ').unwrap_or((text, ""));
    (word, rest.trim_start())
}

fn joins(head: &Block, last: &Block, next: &Block) -> bool {
    let (Some(a), Some(b)) = (last.kind.rank(), next.kind.rank()) else {
        return false;
    };
    (next.source.is_none() || next.source == head.source) && (b > a || (a, b) == (2, 2))
}

struct Builder<'a> {
    by_source: HashMap<Source, &'a Message>,
    ids: HashSet<String>,
    pending: VecDeque<String>,
    seen: HashSet<Source>,
    changed: usize,
    added: usize,
}

impl<'a> Builder<'a> {
    fn build(&mut self, blocks: &[Block]) -> Result<(Entry, Message), String> {
        let head = &blocks[0];
        let line = head.line;

        let base = match head.source {
            None => None,
            Some(source) => {
                let Some(&original) = self.by_source.get(&source) else {
                    return Err(format!(
                        "line {line}: there is no message {}",
                        format_source(source)
                    ));
                };
                if !self.seen.insert(source) {
                    return Err(format!(
                        "line {line}: message {} appears twice; drop the @ref from copies",
                        format_source(source)
                    ));
                }
                Some((source, original))
            }
        };

        let unchanged = base.is_some_and(|(source, original)| {
            let rendered = message_blocks(source, original);
            rendered.len() == blocks.len()
                && rendered
                    .iter()
                    .zip(blocks)
                    .all(|(orig, edited)| orig.same(edited))
        });

        match (base, unchanged) {
            (None, _) => self.added += 1,
            (Some(_), false) => self.changed += 1,
            (Some(_), true) => {}
        }

        let (entry, message) = match head.kind {
            Kind::User | Kind::Note => self.user(head, base, unchanged)?,
            Kind::Checkpoint => self.checkpoint(head, base, unchanged)?,
            Kind::Result => self.result(head, base, unchanged)?,
            Kind::Reasoning | Kind::Assistant | Kind::Call => {
                self.reply(blocks, base, unchanged)?
            }
        };

        if !matches!(message, Message::Tool(_)) && !self.pending.is_empty() {
            return Err(format!(
                "line {line}: a call block before this has no result"
            ));
        }

        self.pending
            .extend(message.tool_calls().iter().map(|call| call.id.clone()));

        Ok((entry, message))
    }

    fn user(
        &self,
        block: &Block,
        base: Option<(Source, &'a Message)>,
        unchanged: bool,
    ) -> Result<(Entry, Message), String> {
        if let Some((source, original)) = base.filter(|_| unchanged) {
            return Ok((Entry::Keep(source), original.clone()));
        }

        // Only a user block's header may list files, so a note's lists none.
        let files = match block.kind {
            Kind::Note => Vec::new(),
            _ => {
                let had = base.map(|(_, original)| original.files());
                resolve_files(block.line, &block.files, had)?
            }
        };
        if block.text.is_empty() && files.is_empty() {
            return Err(format!(
                "line {}: a {} block needs text",
                block.line,
                block.kind.name()
            ));
        }

        let message = match block.kind {
            Kind::Note => Message::Note(block.text.clone()),
            _ => Message::User(User {
                content: block.text.clone(),
                files,
                own: None,
            }),
        };
        Ok((Entry::New(Box::new(message.clone())), message))
    }

    fn checkpoint(
        &self,
        block: &Block,
        base: Option<(Source, &'a Message)>,
        unchanged: bool,
    ) -> Result<(Entry, Message), String> {
        if let Some((source, original)) = base.filter(|_| unchanged) {
            return Ok((Entry::Keep(source), original.clone()));
        }
        if block.text.is_empty() {
            return Err(format!(
                "line {}: a checkpoint block needs text",
                block.line
            ));
        }

        let message = Message::Checkpoint(block.text.clone());
        Ok((Entry::New(Box::new(message.clone())), message))
    }

    fn result(
        &mut self,
        block: &Block,
        base: Option<(Source, &'a Message)>,
        unchanged: bool,
    ) -> Result<(Entry, Message), String> {
        let Some(id) = self.pending.pop_front() else {
            return Err(format!(
                "line {}: this result answers no call block",
                block.line
            ));
        };

        let original = base.and_then(|(source, message)| match message {
            Message::Tool(tool) => Some((source, tool)),
            _ => None,
        });
        if let Some((source, tool)) = original
            && unchanged
            && tool.tool_call_id == id
        {
            return Ok((Entry::Keep(source), tool.clone().into()));
        }

        let message = match original {
            Some((_, tool)) if unchanged => ToolMessage {
                tool_call_id: id,
                ..tool.clone()
            },
            _ => {
                let had = original.map(|(_, tool)| tool.files.as_slice());

                ToolMessage {
                    files: resolve_files(block.line, &block.files, had)?,
                    ..ToolMessage::new(id, ToolResult::new(End::Edited), block.text.clone())
                }
            }
        };
        let message = Message::Tool(message);

        Ok((Entry::New(Box::new(message.clone())), message))
    }

    fn reply(
        &mut self,
        blocks: &[Block],
        base: Option<(Source, &'a Message)>,
        unchanged: bool,
    ) -> Result<(Entry, Message), String> {
        if let Some((source, original)) = base.filter(|_| unchanged) {
            return Ok((Entry::Keep(source), original.clone()));
        }

        let mut reusable: Vec<&Call> = base
            .map(|(_, message)| message.tool_calls().iter().collect())
            .unwrap_or_default();

        let mut reply = Assistant::default();

        for block in blocks {
            match block.kind {
                Kind::Reasoning => reply.reasoning = Some(block.text.clone()),
                Kind::Assistant => reply.content = Some(block.text.clone()),
                Kind::Call => reply.tool_calls.push(self.call(block, &mut reusable)?),
                _ => {}
            }
        }

        if reply.content.is_none() && reply.tool_calls.is_empty() {
            reply.content = Some(String::new());
        }
        let message = Message::Assistant(reply);

        Ok((Entry::New(Box::new(message.clone())), message))
    }

    fn call(&mut self, block: &Block, reusable: &mut Vec<&Call>) -> Result<Call, String> {
        let name = block.tool.clone().unwrap_or_else(|| "shell".into());
        let arguments = build_call_arguments(&name, &block.args, &block.text, block.line)?;

        // Reuse the original call ID when name and arguments are unchanged so
        // its result block can stay `Entry::Keep`.
        let id = if let Some(pos) = reusable
            .iter()
            .position(|call| call.function.name == name && call.function.arguments == arguments)
        {
            reusable.remove(pos).id.clone()
        } else {
            let fresh = (1u64..)
                .map(|n| format!("edit-{n}"))
                .find(|candidate| !self.ids.contains(candidate))
                .expect("unbounded iterator");
            self.ids.insert(fresh.clone());
            fresh
        };

        Ok(Call {
            id,
            kind: CallKind::Function,
            function: Function { name, arguments },
        })
    }
}

fn build_call_arguments(
    tool: &str,
    header_args: &Map<String, Value>,
    body: &str,
    line: usize,
) -> Result<String, String> {
    if let Some(key) = body_key(tool)
        && (!header_args.is_empty() || !body.trim_start().starts_with('{'))
    {
        let mut map = header_args.clone();
        if !body.is_empty() {
            map.insert(key.into(), Value::String(body.to_owned()));
        }
        return Ok(Value::Object(map).to_string());
    }

    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(Value::Object(header_args.clone()).to_string());
    }
    let parsed: Value = serde_json::from_str(trimmed)
        .map_err(|error| format!("line {line}: invalid JSON arguments for {tool}: {error}"))?;
    if !parsed.is_object() {
        return Err(format!(
            "line {line}: arguments for {tool} must be a JSON object"
        ));
    }
    Ok(parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::media::{Kind as MediaKind, Media};
    use serde_json::json;

    fn sample_slots() -> Vec<(Source, Message)> {
        let mut assistant_calls = Assistant::text("Let me check.".into());
        assistant_calls.reasoning = Some("need to inspect files".into());
        assistant_calls.tool_calls = vec![
            Call::shell(
                "c1".into(),
                json!({"command": "ls -la\n::: user", "timeout": 30}).to_string(),
            ),
            Call {
                id: "c2".into(),
                kind: CallKind::Function,
                function: Function {
                    name: "mcp".into(),
                    arguments:
                        json!({"server": "figma", "tool": "get_file", "arguments": {"id": "1"}})
                            .to_string(),
                },
            },
        ];

        let mut user_with_file = User {
            content: "check this".into(),
            ..User::default()
        };
        user_with_file.files.push(
            Media::new(
                MediaKind::Png,
                123,
                Some((10, 10)),
                lh_core::value::Id::try_from("0".repeat(64)).unwrap(),
            )
            .unwrap()
            .named("shot.png".into())
            .unwrap(),
        );

        vec![
            (Source::record(1), user_with_file.into()),
            (Source::record(2), assistant_calls.into()),
            (
                Source::record(3),
                Message::tool("c1".into(), ToolResult::exited(0), "exit 0\nok".into()),
            ),
            (
                Source::record(4),
                Message::tool("c2".into(), ToolResult::exited(0), "{\"ok\":true}".into()),
            ),
            (
                Source { seq: 5, entry: 1 },
                Message::assistant("All good.".into()),
            ),
        ]
    }

    #[test]
    fn an_agent_call_shows_its_prompt_as_its_body() {
        let arguments = json!({"action": "send", "name": "kid", "prompt": "look into it"});
        let mut reply = Assistant::text("On it.".into());
        reply.tool_calls = vec![Call {
            id: "c1".into(),
            kind: CallKind::Function,
            function: Function {
                name: "agent".into(),
                arguments: arguments.to_string(),
            },
        }];
        let started = Message::tool("c1".into(), ToolResult::exited(0), "started".into());
        let slots = vec![
            (Source::record(1), Message::user("go".into())),
            (Source::record(2), reply.into()),
            (Source::record(3), started),
        ];
        let text = render(&slots);

        let call = "::: call agent {\"action\":\"send\",\"name\":\"kid\"}\nlook into it\n";
        assert!(text.contains(call), "{text}");
        assert_eq!(parse(&text, &slots).unwrap().entries, None);
    }

    #[test]
    fn unchanged_round_trip_returns_none_and_adapts_fence() {
        let slots = sample_slots();
        let text = render(&slots);

        // Adaptive fence lengthened because the shell command contains `::: user`.
        assert!(text.starts_with(":::: user @1 -- files: shot.png\ncheck this\n"));
        assert!(text.contains(":::: reasoning @2\nneed to inspect files\n"));
        assert!(text.contains(":::: call shell {\"timeout\":30}\nls -la\n::: user\n"));
        assert!(text.contains(":::: call mcp\n"));
        assert!(text.contains(":::: assistant @5.1\nAll good.\n"));

        let parsed = parse(&text, &slots).unwrap();
        assert_eq!(parsed.entries, None);
        assert_eq!((parsed.changed, parsed.added, parsed.removed), (0, 0, 0));

        // Trailing spaces and CRLF do not count as changes.
        let loose = text.replace("All good.\n", "All good.   \r\n\r\n");
        assert_eq!(parse(&loose, &slots).unwrap().entries, None);
    }

    #[test]
    fn editing_one_message_keeps_neighbors_and_preserves_attachments() {
        let slots = sample_slots();
        let text = render(&slots).replace("check this", "check this carefully");
        let parsed = parse(&text, &slots).unwrap();
        let entries = parsed.entries.expect("changed");

        assert_eq!((parsed.changed, parsed.added, parsed.removed), (1, 0, 0));
        match &entries[0] {
            Entry::New(msg) => {
                assert_eq!(msg.content(), Some("check this carefully"));
                assert_eq!(msg.files().len(), 1);
                assert_eq!(msg.files()[0].name(), Some("shot.png"));
            }
            other => panic!("expected Entry::New, got {other:?}"),
        }
        assert_eq!(entries[1], Entry::Keep(Source::record(2)));
        assert_eq!(entries[2], Entry::Keep(Source::record(3)));
        assert_eq!(entries[3], Entry::Keep(Source::record(4)));
        assert_eq!(entries[4], Entry::Keep(Source { seq: 5, entry: 1 }));
    }

    #[test]
    fn editing_tool_result_marks_status_edited_and_keeps_call() {
        let slots = sample_slots();
        let text = render(&slots).replace("exit 0\nok", "trimmed output");
        let parsed = parse(&text, &slots).unwrap();
        let entries = parsed.entries.expect("changed");

        assert_eq!(entries[1], Entry::Keep(Source::record(2)));
        match &entries[2] {
            Entry::New(msg) => {
                assert_eq!(msg.tool_call_id(), Some("c1"));
                assert_eq!(msg.content(), Some("trimmed output"));
                assert_eq!(msg.result().map(|r| &r.end), Some(&End::Edited));
            }
            other => panic!("expected edited tool result, got {other:?}"),
        }
        assert_eq!(entries[3], Entry::Keep(Source::record(4)));
    }

    #[test]
    fn preamble_comments_are_ignored_and_errors_are_clear() {
        let slots = sample_slots();
        let text = format!("# error: previous issue\n\n{}", render(&slots));
        assert!(body(&text).unwrap().starts_with(":::: user @1"));
        assert_eq!(parse(&text, &slots).unwrap().entries, None);

        // Missing result for a call is rejected.
        let broken = "::: user\nhi\n\n::: call shell\nls\n";
        let err = parse(broken, &slots).unwrap_err();
        assert!(err.contains("no result"), "{err}");

        // Duplicate @ref is rejected.
        let dup = "::: user @1\ncheck this\n\n::: user @1\ncheck this\n";
        let err = parse(dup, &slots).unwrap_err();
        assert!(err.contains("appears twice"), "{err}");
    }

    #[test]
    fn files_header_strips_individual_or_all_attachments_and_rejects_unknowns() {
        let mut slots = sample_slots();
        let Message::User(first) = &mut slots[0].1 else {
            unreachable!("{:?}", slots[0].1);
        };
        first.files.push(
            Media::new(
                MediaKind::Png,
                456,
                Some((20, 20)),
                lh_core::value::Id::try_from("1".repeat(64)).unwrap(),
            )
            .unwrap()
            .named("second.png".into())
            .unwrap(),
        );
        let rendered = render(&slots);
        assert!(rendered.starts_with(":::: user @1 -- files: shot.png, second.png\n"));

        // Removing one filename keeps only the other.
        let drop_one = rendered.replacen("files: shot.png, second.png", "files: second.png", 1);
        let parsed = parse(&drop_one, &slots).unwrap();
        let entries = parsed.entries.expect("changed");
        match &entries[0] {
            Entry::New(msg) => {
                assert_eq!(msg.files().len(), 1);
                assert_eq!(msg.files()[0].name(), Some("second.png"));
                assert_eq!(msg.content(), Some("check this"));
            }
            other => panic!("expected Entry::New, got {other:?}"),
        }

        // Removing the entire `-- files:` suffix strips all files from that message.
        let drop_all = rendered.replacen(" -- files: shot.png, second.png", "", 1);
        let parsed = parse(&drop_all, &slots).unwrap();
        let entries = parsed.entries.expect("changed");
        match &entries[0] {
            Entry::New(msg) => {
                assert!(msg.files().is_empty());
                assert_eq!(msg.content(), Some("check this"));
            }
            other => panic!("expected Entry::New, got {other:?}"),
        }

        // Adding an unknown filename is rejected.
        let fake = rendered.replacen(
            "files: shot.png, second.png",
            "files: shot.png, invented.png",
            1,
        );
        let err = parse(&fake, &slots).unwrap_err();
        assert!(err.contains("invented.png"), "{err}");

        // A note has no files: a block made one lists none, and keeps none.
        let note = rendered.replacen(":::: user @1", ":::: note @1", 1);
        let err = parse(&note, &slots).unwrap_err();
        assert!(err.contains("only user and result blocks"), "{err}");
        let bare = note.replacen(" -- files: shot.png, second.png", "", 1);
        let parsed = parse(&bare, &slots).unwrap();
        let entries = parsed.entries.expect("changed");
        assert_eq!(
            entries[0],
            Entry::New(Box::new(Message::note("check this".into())))
        );
    }
}
