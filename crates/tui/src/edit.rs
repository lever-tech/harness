//! The conversation as text for `$EDITOR`, and back, git-rebase style. Each
//! block starts with a marker line: `::: kind [N] [{arguments}] [-- info]`.
//! `N` is the number of the message the block came from; new blocks have
//! none. A shell block's arguments are its call's, as a JSON object, less the
//! command. An mcp block's are its call's less `arguments`, which is its text.
//! A file block follows its user or result block: its argument is
//! the stored file's `sha256`, or a new one's text is a path. Info is only
//! for reading. Unchanged messages are kept exactly as they were, so the
//! cached prefix stays.
use lh_core::conversation::{Call, Message, Prompt, Role, Status, ToolResult};
use lh_core::{argv::Argv, media::Media};
use lh_core::{record::Entry, wire};
use serde_json::{Map, Value};
use std::collections::{HashSet, VecDeque};

/// The largest text read back from the editor.
pub(crate) const LIMIT: usize = 64 * 1024 * 1024;

/// The launcher as `/environment` shows it: its program first, then each
/// argument, one word per line. One word per line is the only grammar this
/// value has, since a word may hold spaces and quotes and nothing else
/// would say where it ends.
pub(crate) fn launcher(argv: &Argv) -> String {
    let mut text = String::new();
    for word in argv.words() {
        text += &word;
        text.push('\n');
    }
    text
}

/// The launcher `text` names: one word per line, empty lines dropped. An
/// empty program and a NUL are refused, as is one past the bound the session
/// record that keeps it holds to.
pub(crate) fn argv(text: &str) -> lh_core::error::Result<Argv> {
    let words: Vec<String> = (text.lines())
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    let argv = Argv::try_from(words)?;
    if argv.bytes() > lh_core::argv::LAUNCHER_LIMIT {
        return Err(lh_core::error::Error::new("InvalidArgv"));
    }
    Ok(argv)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    System,
    User,
    /// A compaction prompt; the reply after it is the summary.
    Compact,
    /// The prompt that goes on with a turn a compaction cut.
    Resume,
    Reasoning,
    Assistant,
    Shell,
    Mcp,
    Agent,
    Result,
    /// A file of the user or result block above.
    File,
    Prompt,
    /// A complete bounded authored message, including otherwise unrenderable calls.
    Message,
}
const KINDS: [(&str, Kind); 13] = [
    ("system", Kind::System),
    ("user", Kind::User),
    ("compact", Kind::Compact),
    ("resume", Kind::Resume),
    ("thinking", Kind::Reasoning),
    ("assistant", Kind::Assistant),
    ("shell", Kind::Shell),
    ("mcp", Kind::Mcp),
    ("agent", Kind::Agent),
    ("result", Kind::Result),
    ("file", Kind::File),
    ("prompt", Kind::Prompt),
    ("message", Kind::Message),
];
impl Kind {
    fn name(self) -> &'static str {
        KINDS.iter().find(|(_, k)| *k == self).unwrap().0
    }
    /// The order of the parts of one reply.
    fn rank(self) -> Option<u8> {
        match self {
            Kind::Reasoning => Some(0),
            Kind::Assistant => Some(1),
            Kind::Shell | Kind::Mcp | Kind::Agent => Some(2),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct Block {
    kind: Kind,
    number: Option<usize>,
    args: Map<String, Value>,
    text: String,
    info: String,
    line: usize,
}
impl Block {
    fn new(kind: Kind, number: usize, text: &str) -> Self {
        Self {
            kind,
            number: Some(number),
            args: Map::new(),
            text: text.into(),
            info: String::new(),
            line: 0,
        }
    }
    /// Equal but for number, info, and trailing whitespace.
    fn same(&self, other: &Block) -> bool {
        self.kind == other.kind && self.args == other.args && norm(&self.text) == norm(&other.text)
    }
}
/// Text without line-end differences or trailing whitespace.
fn norm(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    lines.join("\n").trim_matches('\n').into()
}

/// The blocks of message `n`, then its files.
fn message_blocks(n: usize, message: &Message) -> Vec<Block> {
    let mut blocks = text_blocks(n, message);
    if blocks
        .first()
        .is_some_and(|block| block.kind == Kind::Message)
    {
        return blocks;
    }
    for file in &message.files {
        let mut args = Map::new();
        args.insert("sha256".into(), file.sha256.clone().into());
        blocks.push(Block {
            number: None,
            args,
            info: file.label(),
            ..Block::new(Kind::File, n, "")
        });
    }
    blocks
}
fn text_blocks(n: usize, message: &Message) -> Vec<Block> {
    if message.tool_calls.iter().any(|call| {
        !matches!(call.function.name.as_str(), "shell" | "mcp" | "agent")
            || call.tool(true, true, true).is_err()
    }) {
        return vec![Block::new(
            Kind::Message,
            n,
            &serde_json::to_string_pretty(message).expect("serializable message"),
        )];
    }
    let content = message.content.as_deref().unwrap_or("");
    match message.role {
        Role::System => vec![Block::new(Kind::System, n, content)],
        Role::User => {
            let kind = match message.prompt {
                Some(Prompt::Compact) => Kind::Compact,
                Some(Prompt::Resume) => Kind::Resume,
                None => Kind::User,
            };
            vec![Block::new(kind, n, content)]
        }
        Role::Tool => {
            let artifact = message.result.as_ref().and_then(|r| r.artifact.as_deref());
            // The file that holds the whole output.
            vec![Block {
                info: artifact.unwrap_or_default().into(),
                args: message
                    .tool_call_id
                    .as_ref()
                    .map(|id| ("call_id".into(), id.clone().into()))
                    .into_iter()
                    .collect(),
                ..Block::new(Kind::Result, n, content)
            }]
        }
        Role::Assistant => {
            let mut blocks = Vec::new();
            // Reasoning the provider hid is an empty block, to keep or delete.
            let hidden = message.provider_state.as_ref().and_then(wire::summary);
            if let Some(reasoning) = &message.reasoning {
                blocks.push(Block::new(Kind::Reasoning, n, reasoning));
            } else if hidden.is_some() {
                blocks.push(Block {
                    info: "hidden by the provider".into(),
                    ..Block::new(Kind::Reasoning, n, "")
                });
            }
            if !content.is_empty() {
                blocks.push(Block::new(Kind::Assistant, n, content));
            }
            for call in &message.tool_calls {
                let arguments = &call.function.arguments;
                let Ok(mut args) = serde_json::from_str::<Map<String, Value>>(arguments) else {
                    continue;
                };
                args.insert("call_id".into(), call.id.clone().into());
                if call.function.name == "mcp" {
                    blocks.push(mcp_block(n, args));
                    continue;
                }
                if call.function.name == "agent" {
                    blocks.push(agent_block(n, args));
                    continue;
                }
                // A call that cannot run shows its arguments as they are.
                let command = call.arguments(true).map_or_else(
                    |_| String::new(),
                    |shell| {
                        args.remove("command");
                        shell.command
                    },
                );
                blocks.push(Block {
                    args,
                    ..Block::new(Kind::Shell, n, &command)
                });
            }
            if blocks.is_empty() {
                blocks.push(Block::new(Kind::Assistant, n, ""));
            }
            // The rest of the reply joins the first block.
            for block in &mut blocks[1..] {
                block.number = None;
            }
            blocks
        }
    }
}

/// An `mcp` call's block: its `arguments` object is the text, pretty.
fn mcp_block(n: usize, mut args: Map<String, Value>) -> Block {
    let text = match args.remove("arguments") {
        Some(arguments @ Value::Object(_)) => {
            serde_json::to_string_pretty(&arguments).unwrap_or_default()
        }
        Some(other) => {
            // Not an object: the call cannot run; it shows as it is.
            args.insert("arguments".into(), other);
            String::new()
        }
        None => String::new(),
    };
    Block {
        args,
        ..Block::new(Kind::Mcp, n, &text)
    }
}

/// An `agent` call's block: its `prompt` is the text.
fn agent_block(n: usize, mut args: Map<String, Value>) -> Block {
    let text = match args.remove("prompt") {
        Some(Value::String(prompt)) => prompt,
        Some(other) => {
            args.insert("prompt".into(), other);
            String::new()
        }
        None => String::new(),
    };
    Block {
        args,
        ..Block::new(Kind::Agent, n, &text)
    }
}

/// The conversation and the prompt as one text.
pub(crate) fn render(messages: &[Message], prompt: &str) -> String {
    let mut all: Vec<Block> = (messages.iter().enumerate())
        .flat_map(|(n, message)| message_blocks(n, message))
        .collect();
    all.push(Block {
        number: None,
        ..Block::new(Kind::Prompt, 0, prompt)
    });
    // A marker longer than any line of text that could be read as one.
    let mut fence = ":::".to_owned();
    while all
        .iter()
        .any(|b| b.text.lines().any(|l| marker(l, &fence)))
    {
        fence.push(':');
    }
    let mut text = String::new();
    for block in &all {
        text += &fence;
        text += " ";
        text += block.kind.name();
        if let Some(n) = block.number {
            text += &format!(" {n}");
        }
        if !block.args.is_empty() {
            text += &format!(" {}", Value::Object(block.args.clone()));
        }
        if !block.info.is_empty() {
            text += &format!(" -- {}", block.info);
        }
        text += "\n";
        if !block.text.is_empty() {
            text += block.text.trim_end_matches('\n');
            text += "\n";
        }
        text += "\n";
    }
    text
}
fn marker(line: &str, fence: &str) -> bool {
    line.strip_prefix(fence)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// What the user made of the text.
#[derive(Debug, PartialEq)]
pub(crate) struct Edit {
    /// The new conversation, or `None` if nothing changed.
    pub(crate) entries: Option<Vec<Entry>>,
    /// The new instructions, if the system block changed.
    pub(crate) instructions: Option<String>,
    pub(crate) prompt: String,
    pub(crate) changed: usize,
    pub(crate) added: usize,
    pub(crate) removed: usize,
}

/// Read the text back against the messages it was made from; `attach` takes
/// in a file the user adds. Errors are plain sentences for the top of the
/// reopened text.
pub(crate) fn parse(
    text: &str,
    messages: &[Message],
    attach: &mut dyn FnMut(&str) -> Result<Media, String>,
) -> Result<Edit, String> {
    let mut blocks = split(text)?;
    let prompt = match blocks.last() {
        Some(block) if block.kind == Kind::Prompt => blocks.pop().unwrap().text,
        _ => String::new(),
    };
    if prompt.len() > lh_front::prompt::INPUT_LIMIT {
        let limit = lh_front::prompt::INPUT_LIMIT / 1024;
        return Err(format!("the prompt is longer than {limit} KiB"));
    }
    if let Some(block) = blocks.iter().find(|b| b.kind == Kind::Prompt) {
        return Err(format!(
            "line {}: the prompt block must be last",
            block.line
        ));
    }
    let mut instructions = None;
    if let Some(block) = blocks.first().filter(|b| b.kind == Kind::System) {
        let old = messages.first().filter(|m| m.role == Role::System);
        if old.is_none_or(|old| !message_blocks(0, old)[0].same(block)) {
            let text = block.text.trim_end_matches('\n');
            if text.trim().is_empty() {
                return Err(format!("line {}: the system block is empty", block.line));
            }
            instructions = Some(format!("{text}\n"));
        }
        blocks.remove(0);
    }
    let mut builder = Builder {
        messages,
        attach,
        ids: (messages.iter().flat_map(|m| &m.tool_calls))
            .map(|c| c.id.clone())
            .collect(),
        pending: VecDeque::new(),
        seen: HashSet::new(),
        edit: Edit {
            entries: None,
            instructions,
            prompt,
            changed: 0,
            added: 0,
            removed: 0,
        },
    };
    let mut entries = vec![Entry::Keep(0)];
    let mut start = 0;
    while start < blocks.len() {
        let mut end = start + 1;
        while end < blocks.len() && joins(&blocks[start], &blocks[end - 1], &blocks[end]) {
            end += 1;
        }
        entries.push(builder.message(&blocks[start..end])?);
        start = end;
    }
    let values = entries.iter().skip(1).map(|entry| match entry {
        Entry::Keep(n) => &messages[*n],
        Entry::New(message) => message.as_ref(),
    });
    lh_core::conversation::Transcript::authored(values)
        .map_err(|error| format!("the edited messages are not valid: {}", error.name()))?;
    let mut edit = builder.edit;
    edit.changed += edit.instructions.is_some() as usize;
    edit.removed = (1..messages.len())
        .filter(|n| !builder.seen.contains(n))
        .count();
    let kept = (0..messages.len()).map(Entry::Keep);
    if !entries.iter().cloned().eq(kept) {
        edit.entries = Some(entries);
    }
    Ok(edit)
}

/// The text from the first block on, without anything written above it.
pub(crate) fn body(text: &str) -> Option<&str> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        if fence(line.trim_end_matches('\n')).is_some() {
            return Some(&text[at..]);
        }
        at += line.len();
    }
    None
}
/// The marker of a block line: three or more colons, then a space or the end.
fn fence(line: &str) -> Option<&str> {
    let colons = line.len() - line.trim_start_matches(':').len();
    let rest = &line[colons..];
    (colons >= 3 && (rest.is_empty() || rest.starts_with(' '))).then(|| &line[..colons])
}

/// The blocks of the text, without blank lines around their text. Lines
/// before the first marker are ignored.
fn split(text: &str) -> Result<Vec<Block>, String> {
    let mut lines = text.lines().enumerate();
    let Some(fence) = lines
        .by_ref()
        .find_map(|(i, l)| fence(l).map(|f| (i, l, f)))
    else {
        return Err("no blocks found".into());
    };
    let (first, header, fence) = fence;
    let mut blocks = vec![block(first + 1, &header[fence.len()..])?];
    let mut text = Vec::new();
    for (i, line) in lines {
        if marker(line, fence) {
            blocks.last_mut().unwrap().text = text.join("\n").trim_matches('\n').into();
            text.clear();
            blocks.push(block(i + 1, &line[fence.len()..])?);
        } else {
            text.push(line);
        }
    }
    blocks.last_mut().unwrap().text = text.join("\n").trim_matches('\n').into();
    Ok(blocks)
}
/// A marker line after its colons: kind, number, arguments, info.
fn block(line: usize, rest: &str) -> Result<Block, String> {
    let fail = |what: String| Err(format!("line {line}: {what}"));
    let (name, mut rest) = word(rest);
    let Some(&(_, kind)) = KINDS.iter().find(|(n, _)| *n == name) else {
        return match name {
            "" | "--" => fail("a block needs a kind".into()),
            _ => fail(format!("unknown block kind {name:?}")),
        };
    };
    let (next, after) = word(rest);
    let mut number = None;
    if next.starts_with(|c: char| c.is_ascii_digit()) {
        let Ok(n) = next.parse() else {
            return fail(format!("{next:?} is not a message number"));
        };
        (number, rest) = (Some(n), after);
    }
    let mut args = Map::new();
    if rest.starts_with('{') {
        let mut values = serde_json::Deserializer::from_str(rest).into_iter();
        match values.next() {
            Some(Ok(object))
                if matches!(
                    kind,
                    Kind::Shell | Kind::Mcp | Kind::Agent | Kind::File | Kind::Result
                ) =>
            {
                args = object;
            }
            Some(Ok(_)) => {
                return fail(
                    "only shell, mcp, agent, result, and file blocks take arguments".into(),
                );
            }
            _ => return fail("the arguments are not a JSON object".into()),
        }
        rest = rest[values.byte_offset()..].trim_start();
    }
    if !(rest.is_empty() || rest == "--" || rest.starts_with("-- ")) {
        return fail(format!("{:?} does not belong here", word(rest).0));
    }
    Ok(Block {
        kind,
        number,
        args,
        text: String::new(),
        info: String::new(),
        line,
    })
}
/// The first word of `text`, and the text after it.
fn word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    let (word, rest) = text.split_once(' ').unwrap_or((text, ""));
    (word, rest.trim_start())
}
/// Whether `next` continues the message that `head` starts and `last` ends:
/// a file without a number under a user or result block, or, with no number
/// or the head's, a later part of a reply.
fn joins(head: &Block, last: &Block, next: &Block) -> bool {
    if next.kind == Kind::File {
        return next.number.is_none() && matches!(head.kind, Kind::User | Kind::Result);
    }
    let (Some(a), Some(b)) = (last.kind.rank(), next.kind.rank()) else {
        return false;
    };
    (next.number.is_none() || next.number == head.number) && (b > a || (a, b) == (2, 2))
}

struct Builder<'a> {
    messages: &'a [Message],
    /// Reads and stores a file the user adds, by its path.
    attach: &'a mut dyn FnMut(&str) -> Result<Media, String>,
    /// Call IDs in use, so new ones are unique.
    ids: HashSet<String>,
    /// Calls still waiting for their result block.
    pending: VecDeque<String>,
    seen: HashSet<usize>,
    edit: Edit,
}
impl Builder<'_> {
    /// The entry for one message's blocks.
    fn message(&mut self, blocks: &[Block]) -> Result<Entry, String> {
        let head = &blocks[0];
        let line = head.line;
        let base = match head.number {
            None => None,
            Some(n) if n == 0 || n >= self.messages.len() => {
                return Err(format!("line {line}: there is no message {n}"));
            }
            Some(n) if !self.seen.insert(n) => {
                return Err(format!(
                    "line {line}: message {n} appears twice; drop the number from copies"
                ));
            }
            Some(n) => Some((n, &self.messages[n])),
        };
        let unchanged = base.is_some_and(|(n, message)| {
            let original = message_blocks(n, message);
            original.len() == blocks.len() && original.iter().zip(blocks).all(|(a, b)| a.same(b))
        });
        match (base, unchanged) {
            (None, _) => self.edit.added += 1,
            (Some(_), false) => self.edit.changed += 1,
            (Some(_), true) => {}
        }
        let message = match head.kind {
            Kind::System => return Err(format!("line {line}: the system block must come first")),
            Kind::File => {
                return Err(format!(
                    "line {line}: a file block goes under a user or result block"
                ));
            }
            Kind::User if head.text.trim().is_empty() && blocks.len() == 1 => {
                return Err(format!("line {line}: a user block needs text or a file"));
            }
            Kind::Compact | Kind::Resume if head.text.trim().is_empty() => {
                return Err(format!(
                    "line {line}: a {} block needs text",
                    head.kind.name()
                ));
            }
            Kind::User | Kind::Compact | Kind::Resume => match base {
                Some((_, message)) if unchanged => message.clone(),
                _ => Message {
                    prompt: match head.kind {
                        Kind::Compact => Some(Prompt::Compact),
                        Kind::Resume => Some(Prompt::Resume),
                        _ => None,
                    },
                    files: self.files(&blocks[1..], base, true)?,
                    ..Message::text(Role::User, head.text.clone())
                },
            },
            Kind::Message => serde_json::from_str::<Message>(&head.text)
                .map_err(|_| format!("line {line}: a message block holds a message JSON object"))?,
            Kind::Result => self.result(blocks, base, unchanged)?,
            _ => self.reply(blocks, base, unchanged)?,
        };
        if message.role != Role::Tool {
            self.pending.clear();
        }
        self.pending
            .extend(message.tool_calls.iter().map(|c| c.id.clone()));
        match base {
            Some((n, original)) if *original == message => Ok(Entry::Keep(n)),
            _ => Ok(Entry::New(Box::new(message))),
        }
    }
    /// A result answers the oldest call without one. One that only lost its
    /// file keeps its result, and says the user removed it.
    fn result(
        &mut self,
        blocks: &[Block],
        base: Option<(usize, &Message)>,
        unchanged: bool,
    ) -> Result<Message, String> {
        let block = &blocks[0];
        let id = block
            .args
            .get("call_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| base.and_then(|(_, m)| m.tool_call_id.clone()))
            .or_else(|| self.pending.pop_front())
            .ok_or_else(|| format!("line {}: give this result a call_id", block.line))?;
        if let Some(at) = self.pending.iter().position(|pending| *pending == id) {
            self.pending.remove(at);
        }
        if block.args.keys().any(|key| key != "call_id") {
            return Err(format!("line {}: a result takes only call_id", block.line));
        }
        let files = self.files(&blocks[1..], base, false)?;
        let original = base.filter(|(_, m)| m.role == Role::Tool);
        let kept = original.is_some_and(|(n, m)| text_blocks(n, m)[0].same(block));
        let original = original.map(|(_, m)| m);
        Ok(match original {
            Some(message) if unchanged => Message {
                tool_call_id: Some(id),
                ..message.clone()
            },
            Some(message) if kept => {
                let mut content = message.content.clone().unwrap_or_default();
                for file in message.files.iter().filter(|f| !files.contains(f)) {
                    let label = file.label();
                    let removed = format!("removed by the user: {label}");
                    content = content.replacen(&format!("attached: {label}"), &removed, 1);
                }
                Message {
                    tool_call_id: Some(id),
                    content: Some(content),
                    files,
                    ..message.clone()
                }
            }
            _ => {
                let artifact = original.and_then(|m| m.result.as_ref()?.artifact.clone());
                let result = ToolResult {
                    artifact,
                    ..ToolResult::new(Status::Edited)
                };
                Message {
                    files,
                    ..Message::tool(id, result, block.text.clone())
                }
            }
        })
    }
    /// The files under a user or result block. A kept one names its
    /// `sha256`, which must be a file of the message it follows; a new one,
    /// under a user block only, is a path.
    fn files(
        &mut self,
        blocks: &[Block],
        base: Option<(usize, &Message)>,
        user: bool,
    ) -> Result<Vec<Media>, String> {
        let mut files = Vec::new();
        for block in blocks {
            let line = block.line;
            let sha256 = block.args.get("sha256").and_then(Value::as_str);
            let file = match sha256 {
                Some(sha256) if block.args.len() == 1 && block.text.is_empty() => {
                    let own = base.and_then(|(_, m)| m.files.iter().find(|f| f.sha256 == sha256));
                    own.cloned().ok_or_else(|| {
                        format!("line {line}: this file is not one of the message's above; files do not move between messages")
                    })?
                }
                None if block.args.is_empty() && !block.text.is_empty() && user => {
                    (self.attach)(&block.text).map_err(|why| format!("line {line}: {why}"))?
                }
                None if block.args.is_empty() && !user => {
                    return Err(format!("line {line}: files are added under a user block"));
                }
                _ => {
                    return Err(format!(
                        "line {line}: a file block holds a path, or the sha256 of a file it had"
                    ));
                }
            };
            if files.contains(&file) {
                return Err(format!("line {line}: this file is in the message already"));
            }
            files.push(file);
        }
        Ok(files)
    }
    /// A reply: reasoning, text, and calls, in that order.
    fn reply(
        &mut self,
        blocks: &[Block],
        base: Option<(usize, &Message)>,
        unchanged: bool,
    ) -> Result<Message, String> {
        if let Some((_, message)) = base.filter(|_| unchanged) {
            return Ok(message.clone());
        }
        let original = base.map(|(_, m)| m).filter(|m| m.role == Role::Assistant);
        let mut message = Message::text(Role::Assistant, String::new());
        message.content = None;
        let mut calls = Vec::new();
        for block in blocks {
            match block.kind {
                Kind::Reasoning => {
                    // Thinking kept as it was stays byte for byte, so its
                    // seal still goes back; changed, the seal no longer
                    // says it, and goes back only if the change is undone.
                    let reasoning = original.and_then(|m| m.reasoning.as_deref());
                    message.reasoning = match norm(reasoning.unwrap_or("")) == norm(&block.text) {
                        true => reasoning.map(Into::into),
                        false => Some(block.text.clone()).filter(|text| !text.trim().is_empty()),
                    };
                    let state = original.and_then(|m| m.provider_state.as_ref());
                    message.provider_state = state.and_then(|state| state.wire.edited(state));
                }
                Kind::Assistant => message.content = Some(block.text.clone()),
                _ => {
                    let id = original
                        .and_then(|m| m.tool_calls.get(calls.len()))
                        .map(|c| c.id.as_str());
                    calls.push(self.call(block, id)?);
                }
            }
        }
        let text = message.content.as_deref().unwrap_or_default();
        if calls.is_empty() && text.trim().is_empty() {
            return Err(format!(
                "line {}: an assistant reply needs text or a call",
                blocks[0].line
            ));
        }
        message.tool_calls = calls;
        Ok(message)
    }
    /// Existing IDs survive edits; explicit call_id permits authored reuse or
    /// rebinding. Only a brand-new block without an ID receives a fresh name.
    fn call(&mut self, block: &Block, original: Option<&str>) -> Result<Call, String> {
        let line = block.line;
        let mut args = block.args.clone();
        let explicit = args
            .remove("call_id")
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("line {line}: call_id must be a string"))
            })
            .transpose()?;
        let id = explicit
            .or_else(|| original.map(str::to_owned))
            .unwrap_or_else(|| {
                (1..)
                    .map(|n| format!("edit-{n}"))
                    .find(|id| !self.ids.contains(id))
                    .unwrap()
            });
        self.ids.insert(id.clone());
        let mut call = Call::shell(id, String::new());
        if block.kind == Kind::Mcp {
            call.function.name = "mcp".into();
            if !block.text.is_empty() {
                let arguments = serde_json::from_str::<Map<String, Value>>(&block.text);
                let arguments = arguments.map_err(|_| {
                    format!("line {line}: an mcp block's text is its arguments, a JSON object")
                })?;
                args.insert("arguments".into(), arguments.into());
            }
        } else if block.kind == Kind::Agent {
            call.function.name = "agent".into();
            if !block.text.is_empty() {
                args.insert("prompt".into(), block.text.clone().into());
            }
        } else {
            args.insert("command".into(), block.text.clone().into());
        }
        call.function.arguments = Value::Object(args).to_string();
        let name = block.kind.name();
        call.validate().map_err(|e| {
            format!(
                "line {line}: the {name} arguments are not valid: {}",
                e.name()
            )
        })?;
        call.tool(true, true, true)
            .map_err(|why| format!("line {line}: the {name} arguments are not valid: {why}"))?;
        Ok(call)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lh_core::conversation::Replay;
    use lh_core::wire::Wire;
    use lh_testkit::{Rng, fuzz};
    use serde_json::json;

    fn conversation() -> Vec<Message> {
        let mut call = Message::text(Role::Assistant, "Looking.".into());
        call.reasoning = Some("think".into());
        let arguments = r#"{"command":"ls\n::: user","timeout":30}"#.into();
        call.tool_calls = vec![Call::shell("c1".into(), arguments)];
        let result = ToolResult {
            exit_code: Some(0),
            output_bytes: 2,
            artifact: Some("tool-0.bin".into()),
            ..ToolResult::new(Status::Exited)
        };
        vec![
            Message::text(Role::System, "be brief".into()),
            Message::text(Role::User, "hi".into()),
            call,
            Message::tool("c1".into(), result, "exit 0\n\na\n".into()),
            Message::text(Role::Assistant, "done".into()),
        ]
    }
    fn chat(text: &str, messages: &[Message]) -> Result<Edit, String> {
        parse(text, messages, &mut |_| Err("no".into()))
    }
    /// The new message at `n` of what `text` reads back as.
    fn made(text: &str, messages: &[Message], n: usize) -> Message {
        new_at(chat(text, messages).unwrap(), n)
    }
    fn new_at(edit: Edit, n: usize) -> Message {
        let Some(Entry::New(message)) = edit.entries.unwrap().get(n).cloned() else {
            panic!("no new message at {n}")
        };
        *message
    }
    fn entries(edit: &Edit) -> Vec<String> {
        let entries = edit.entries.as_ref().unwrap();
        (entries.iter())
            .map(|entry| match entry {
                Entry::Keep(n) => n.to_string(),
                Entry::New(message) => message.content.clone().unwrap_or_default(),
            })
            .collect()
    }
    /// Each of `cases` fails to read back, saying its problem.
    fn fails(cases: impl IntoIterator<Item = (String, &'static str)>, messages: &[Message]) {
        for (text, problem) in cases {
            assert_eq!(chat(&text, messages).unwrap_err(), problem, "{text}");
        }
    }

    #[test]
    fn authored_unanswered_reordered_and_rebound_ids_are_preserved_not_paired_or_renumbered() {
        let messages = conversation();
        let text = render(&messages, "");
        assert!(text.contains(r#""call_id":"c1""#));
        let text = text.replace(r#""call_id":"c1""#, r#""call_id":"rebound""#);
        let (reply, result) = (made(&text, &messages, 2), made(&text, &messages, 3));
        assert_eq!(reply.tool_calls[0].id, "rebound");
        assert_eq!(result.tool_call_id.as_deref(), Some("rebound"));
        assert_eq!(result.result.as_ref().unwrap().status, Status::Edited);
        let unanswered = "::: system 0\nbe brief\n::: shell {\"call_id\":\"reused\"}\nprintf no-effect\n::: assistant\nno balancing result\n::: result {\"call_id\":\"unmatched\"}\nauthored observation\n";
        assert_eq!(made(unanswered, &messages, 1).tool_calls[0].id, "reused");
        let result = made(unanswered, &messages, 3);
        assert_eq!(result.tool_call_id.as_deref(), Some("unmatched"));
    }
    #[test]
    fn mcp_calls_show_as_mcp_blocks_and_come_back() {
        let mut messages = conversation();
        let mcp = |id: &str, arguments: Value| Call {
            function: lh_core::conversation::Function {
                name: "mcp".into(),
                arguments: arguments.to_string(),
            },
            ..Call::shell(id.into(), String::new())
        };
        let log = json!({"server": "git", "tool": "log", "arguments": {"n": 1}});
        messages[2].tool_calls = vec![mcp("c1", log), mcp("c2", json!({"server": "git"}))];
        let listed = Message::tool("c2".into(), ToolResult::new(Status::Exited), "x".into());
        messages.insert(4, listed);
        let text = render(&messages, "");
        let call = "::: mcp {\"call_id\":\"c1\",\"server\":\"git\",\"tool\":\"log\"}\n{\n  \"n\": 1\n}\n\n";
        assert!(text.contains(call), "{text}");
        let bare = "::: mcp {\"call_id\":\"c2\",\"server\":\"git\"}\n\n";
        assert!(text.contains(bare), "{text}");
        assert_eq!(chat(&text, &messages).unwrap().entries, None);
        // Changed arguments make a new mcp call.
        let reply = made(&text.replace("\"n\": 1", "\"n\": 2"), &messages, 2);
        let call = &reply.tool_calls[0];
        assert_eq!(call.function.name, "mcp");
        let arguments: Value = serde_json::from_str(&call.function.arguments).unwrap();
        let changed = json!({"server": "git", "tool": "log", "arguments": {"n": 2}});
        assert_eq!(arguments, changed);
        let server = &reply.tool_calls[1].function.arguments;
        assert_eq!(server, r#"{"server":"git"}"#);
        // Text that is not an object, or arguments without a tool, fail.
        let untooled = "line 13: the mcp arguments are not valid: arguments need a tool to call: give tool too";
        let unparsed = "line 13: an mcp block's text is its arguments, a JSON object";
        let cases = [
            (text.replace("\"n\": 1", "\"n\" 1"), unparsed),
            (text.replace(",\"tool\":\"log\"", ""), untooled),
        ];
        fails(cases, &messages);
    }
    #[test]
    fn unchanged_text_keeps_everything_and_returns_the_prompt() {
        let messages = conversation();
        let text = render(&messages, "next\nline");
        assert!(text.starts_with(":::: system 0\nbe brief\n\n:::: user 1\nhi\n"));
        assert!(text.contains(":::: shell {\"call_id\":\"c1\",\"timeout\":30}\nls\n::: user\n"));
        assert!(text.contains(":::: result 3 {\"call_id\":\"c1\"} -- tool-0.bin\nexit 0\n\na\n\n"));
        assert!(text.ends_with(":::: prompt\nnext\nline\n\n"));
        let edit = chat(&text, &messages).unwrap();
        assert_eq!((edit.entries, edit.instructions), (None, None));
        assert_eq!(edit.prompt, "next\nline");
        // The instructions are the system block's text.
        let edit = chat(&text.replace("be brief", "be long"), &messages).unwrap();
        let instructions = Some("be long\n".to_owned());
        let read = (edit.entries, edit.instructions, edit.changed);
        assert_eq!(read, (None, instructions, 1));
        // Line ends and trailing spaces are not changes.
        let loose = text
            .replace("hi\n", "hi  \r\n")
            .replace("done\n", "done\n\n\n");
        assert_eq!(chat(&loose, &messages).unwrap().entries, None);
    }
    #[test]
    fn changes_keep_the_messages_around_them() {
        let messages = conversation();
        let whole = || render(&messages, "");
        let counts = |edit: &Edit| (edit.changed, edit.added, edit.removed);
        let edit = chat(&whole().replace("\nhi\n", "\nhello\n"), &messages).unwrap();
        assert_eq!(entries(&edit), ["0", "hello", "2", "3", "4"]);
        assert_eq!(counts(&edit), (1, 0, 0));
        // A changed result is the user's; its output file stays.
        let result = made(&whole().replace("\na\n", "\nb\n"), &messages, 3);
        assert_eq!(result.tool_call_id.as_deref(), Some("c1"));
        let result = result.result.unwrap();
        assert_eq!(result.status, Status::Edited);
        assert_eq!(result.artifact.as_deref(), Some("tool-0.bin"));
        // Removing the last reply; adding a reply with a call and its result.
        let text = render(&messages[..4], "").replace(":::: prompt\n\n", "")
            + ":::: assistant\nagain\n:::: shell\npwd\n:::: result\nexit 0\n:::: prompt\n";
        let edit = chat(&text, &messages).unwrap();
        assert_eq!(entries(&edit), ["0", "1", "2", "3", "again", "exit 0"]);
        assert_eq!(counts(&edit), (0, 2, 1));
        let call = &new_at(edit, 4).tool_calls[0];
        assert_eq!(call.id, "edit-1");
        assert_eq!(call.function.arguments, r#"{"command":"pwd"}"#);
        // Blocks without a number join the reply above them.
        let text = whole().replace(":::: assistant\n", ":::: assistant 2\n");
        assert_eq!(chat(&text, &messages).unwrap().entries, None);
        let called = ":::: shell\npwd\n:::: result\nexit 0\n:::: prompt";
        let edit = chat(&whole().replace(":::: prompt", called), &messages).unwrap();
        assert_eq!(entries(&edit), ["0", "1", "2", "3", "done", "exit 0"]);
        assert_eq!(counts(&edit), (1, 1, 0));
        // A changed reply retains IDs; an unchanged result retains its occurrence.
        let edit = chat(&whole().replace("Looking.", "Look."), &messages).unwrap();
        assert_eq!(edit.entries.as_ref().unwrap()[3], Entry::Keep(3));
        assert_eq!(new_at(edit, 2).tool_calls[0].id, "c1");
    }
    #[test]
    fn files_show_after_their_message_and_can_be_removed_or_added() {
        let mut messages = conversation();
        let file = |sha: char, name: Option<&str>| Media {
            kind: lh_core::media::Kind::Png,
            bytes: 2048,
            width: 3,
            height: 2,
            sha256: sha.to_string().repeat(64),
            name: name.map(Into::into),
        };
        let (viewed, given) = (file('a', None), file('b', Some("x.png")));
        messages[1].files = vec![given.clone()];
        messages[3].files = vec![viewed.clone()];
        messages[3].content = Some("exit 0\nattached: image/png 3x2, 2 KiB\n\na\n".into());
        let text = render(&messages, "");
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let user = format!(
            ":::: user 1\nhi\n\n:::: file {{\"sha256\":\"{b}\"}} -- x.png, image/png 3x2, 2 KiB\n"
        );
        assert!(text.contains(&user), "{text}");
        let result = format!(":::: file {{\"sha256\":\"{a}\"}} -- image/png 3x2, 2 KiB\n");
        assert!(text.contains(&result));
        let mut added = Vec::new();
        let mut attach = |path: &str| {
            added.push(path.to_owned());
            Ok(file('c', Some(path)))
        };
        assert_eq!(parse(&text, &messages, &mut attach).unwrap().entries, None);
        // Removed from a result: the result stays, and says so.
        let tool = made(&text.replace(&result, ""), &messages, 3);
        assert_eq!((tool.files.len(), &tool.result), (0, &messages[3].result));
        let removed = "exit 0\nremoved by the user: image/png 3x2, 2 KiB\n\na\n";
        assert_eq!(tool.content.as_deref(), Some(removed));
        // Added under a user block, beside the one it had.
        let more = user.clone() + ":::: file\nshot.png\n";
        let edit = parse(&text.replace(&user, &more), &messages, &mut attach);
        let prompt = new_at(edit.unwrap(), 1);
        assert_eq!(prompt.files, [given, file('c', Some("shot.png"))]);
        assert_eq!(added, ["shot.png"]);
        // A user block may hold only files.
        let bare = text.replace(&user, &user.replacen("hi\n", "", 1));
        let prompt = made(&bare, &messages, 1);
        let read = (prompt.content.as_deref(), &prompt.files[..]);
        assert_eq!(read, (Some(""), &messages[1].files[..]));
        // Files do not move, and are added only under a user block.
        let moved = format!("{}:::: prompt", result.replace(&a, &b));
        let twice = user.clone() + &user[user.find(":::: file").unwrap()..];
        // Each text, in order, with the problem its line of `problems` names.
        let texts = [
            text.replace(&result, &result.replace(&a, &b)),
            text.replace(&result, ":::: file\nshot.png\n"),
            text.replace(&user, &(user.clone() + ":::: file {\"x\":1}\n")),
            text.replace(&result, "").replace(":::: prompt", &moved),
            text.replace(&user, &twice),
            text.replace(&user, ":::: user 1\n"),
        ];
        let problems = "\
            line 25: this file is not one of the message's above; files do not move between messages
            line 25: files are added under a user block
            line 8: a file block holds a path, or the sha256 of a file it had
            line 29: a file block goes under a user or result block
            line 8: this file is in the message already
            line 4: a user block needs text or a file";
        fails(
            texts.into_iter().zip(problems.lines().map(str::trim_start)),
            &messages,
        );
    }
    #[test]
    fn compaction_prompts_keep_their_kind() {
        let mut messages = conversation();
        messages[1].prompt = Some(Prompt::Compact);
        let text = render(&messages, "");
        assert!(text.contains(":::: compact 1\nhi\n"));
        assert_eq!(chat(&text, &messages).unwrap().entries, None);
        let user = made(&text.replace(":::: compact 1", ":::: user 1"), &messages, 1);
        assert_eq!(user.prompt, None);
        let text = "::: system 0\nbe brief\n::: user 1\nhi\n::: compact\nagain\n";
        assert_eq!(made(text, &messages, 2).prompt, Some(Prompt::Compact));
        let text = "::: system 0\nbe brief\n::: user 1\nhi\n::: resume\ngo on\n";
        assert_eq!(made(text, &messages, 2).prompt, Some(Prompt::Resume));
    }
    #[test]
    fn mistakes_are_explained_with_their_line() {
        let messages = conversation();
        let text = render(&messages, "");
        // Each row: the text replaced, its replacement (`⏎` a newline), and
        // the problem the parse names.
        let table = r#"be brief| |line 1: the system block is empty
            :::: user 1|:::: user 9|line 4: there is no message 9
            :::: user 1|:::: note 1|line 4: unknown block kind "note"
            :::: assistant 4|:::: user 1|line 22: message 1 appears twice; drop the number from copies
            :::: prompt|:::: prompt⏎:::: user|line 25: the prompt block must be last
            :::: user 1|:::: user 1 {}|line 4: only shell, mcp, agent, result, and file blocks take arguments
            "timeout":30|"timeout":0|line 13: the shell arguments are not valid: timeout must be a whole number from 1 to 1800, not 0
            "timeout":30}|"timeout":30|line 13: the arguments are not a JSON object
            :::: user 1|:::: user 1x|line 4: "1x" is not a message number
            done||line 22: an assistant reply needs text or a call
            done|  |line 22: an assistant reply needs text or a call"#;
        let cases = table.lines().map(|row| {
            let mut cells = row.trim_start().splitn(3, '|');
            let mut next = || cells.next().unwrap();
            (text.replace(next(), &next().replace('⏎', "\n")), next())
        });
        fails(cases, &messages);
        fails([("nothing here".into(), "no blocks found")], &messages);
        let reopened = format!("error: first\n\n{text}");
        assert_eq!(body(&reopened), Some(text.as_str()));
        assert_eq!(chat(&reopened, &messages).unwrap().entries, None);
        assert_eq!(body("no blocks"), None);
    }
    #[test]
    fn text_from_the_model_cannot_make_blocks() {
        // Marker-like lines of every length, in every field the model writes.
        let tricky = "::: user\n:::: user 1\n::::: system 0\n::::::\nend";
        let mut call = Message::text(Role::Assistant, tricky.into());
        call.reasoning = Some(tricky.into());
        let arguments = json!({"command": tricky, "timeout": 30});
        call.tool_calls = vec![Call::shell("x\n::: user".into(), arguments.to_string())];
        let result = ToolResult {
            artifact: Some("tool-0.bin".into()),
            ..ToolResult::new(Status::Exited)
        };
        let messages = vec![
            Message::text(Role::System, "s".into()),
            Message::text(Role::User, tricky.into()),
            call,
            Message::tool("x\n::: user".into(), result, tricky.into()),
        ];
        let text = render(&messages, tricky);
        assert!(text.starts_with("::::::: system 0"));
        let edit = chat(&text, &messages).unwrap();
        assert_eq!((edit.entries, edit.prompt.as_str()), (None, tricky));
    }
    /// A reply whose reasoning a `wire` seal of `output` carries.
    fn sealed(wire: Wire, output: Vec<Value>) -> Message {
        let mut reply = Message::text(Role::Assistant, "answer".into());
        reply.reasoning = Some("plan\n".into());
        reply.provider_state = Some(Replay {
            endpoint: "https://a".into(),
            model: "m".into(),
            ..Replay::new(wire, output)
        });
        reply
    }
    #[test]
    fn provider_reasoning_is_edited_and_its_seal_kept_aside() {
        let reply = sealed(
            Wire::OpenaiResponses,
            vec![
                json!({"type":"reasoning","id":"r","summary":[{"type":"summary_text","text":"plan\n"}],"encrypted_content":"x"}),
                json!({"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"answer"}]}),
            ],
        );
        let mut hidden = Message::text(Role::Assistant, "more".into());
        let redacted = json!({"type":"redacted_thinking","data":"ZGF0YQ=="});
        let output = vec![redacted, json!({"type":"text","text":"more"})];
        hidden.provider_state = Some(Replay::new(Wire::AnthropicMessages, output));
        let messages = vec![
            Message::text(Role::System, "s".into()),
            Message::text(Role::User, "hi".into()),
            reply,
            Message::text(Role::User, "and".into()),
            hidden,
        ];
        let text = render(&messages, "");
        let hidden = "::: thinking 4 -- hidden by the provider\n";
        assert!(text.contains("::: thinking 2\nplan\n") && text.contains(hidden));
        // New text keeps the thinking as it was, and the seal's reasoning.
        let changed = made(&text.replace("\nanswer\n", "\nbetter\n"), &messages, 2);
        assert_eq!(changed.reasoning.as_deref(), Some("plan\n"));
        let kept = changed.provider_state.as_ref().unwrap();
        let output = &messages[2].provider_state.as_ref().unwrap().output;
        assert_eq!(kept.output, output[..1]);
        let source = (kept.endpoint.as_str(), kept.wire, kept.model.as_str());
        assert_eq!(source, ("https://a", Wire::OpenaiResponses, "m"));
        assert_eq!(wire::summary(kept).as_deref(), changed.reasoning.as_deref());
        // Changed thinking keeps the seal, which no longer says it.
        let changed = made(&text.replace("\nplan\n", "\nother\n"), &messages, 2);
        assert_eq!(changed.reasoning.as_deref(), Some("other"));
        assert_eq!(changed.provider_state.as_ref().unwrap().output.len(), 1);
        // Thinking written into the hidden block is the reply's own.
        let written = format!("{hidden}mine\n");
        let changed = made(&text.replace(hidden, &written), &messages, 4);
        assert_eq!(changed.reasoning.as_deref(), Some("mine"));
        assert!(changed.provider_state.is_some());
        // Deleted, the thinking and its seal go.
        let changed = made(&text.replace("::: thinking 2\nplan\n", ""), &messages, 2);
        assert_eq!((changed.reasoning, changed.provider_state), (None, None));
        assert_eq!(changed.content.as_deref(), Some("answer"));
        // Blank, it is none.
        let changed = made(&text.replace("\nplan\n", "\n \n"), &messages, 2);
        assert_eq!(changed.reasoning, None);
        // Thinking may be written into any reply.
        let thought = "::: thinking\nnew\n::: assistant\nx\n::: prompt";
        let edit = chat(&text.replace("::: prompt", thought), &messages).unwrap();
        let last = edit.entries.as_ref().unwrap().len() - 1;
        assert_eq!(new_at(edit, last).reasoning.as_deref(), Some("new"));
    }
    #[test]
    fn an_edited_chat_thinking_keeps_no_details() {
        // Chat's details do not say their text, so an edit clears them.
        let details = json!({"type":"reasoning.text","text":"plan\n","signature":"s"});
        let messages = vec![
            Message::text(Role::System, "s".into()),
            Message::text(Role::User, "hi".into()),
            sealed(Wire::ChatCompletions, vec![details]),
        ];
        let text = render(&messages, "");
        assert!(text.contains("::: thinking 2\nplan\n"));
        assert_eq!(chat(&text, &messages).unwrap().entries, None);
        let changed = made(&text.replace("\nplan\n", "\nother\n"), &messages, 2);
        assert_eq!(changed.reasoning.as_deref(), Some("other"));
        assert_eq!(changed.provider_state, None);
    }

    /// Lines a block could be mistaken for, and blank ones.
    fn text(rng: &mut Rng) -> String {
        let lines: Vec<_> = "a||  |é |::: user|:::: prompt 3|:::|-- b|x\r"
            .split('|')
            .collect();
        let lines: Vec<_> = (0..rng.range(1..=4)).map(|_| *rng.pick(&lines)).collect();
        lines.join("\n")
    }
    /// A random whole conversation: every call has its result.
    fn random(rng: &mut Rng) -> Vec<Message> {
        let mut messages = vec![Message::text(Role::System, text(rng))];
        let mut id = 0;
        for _ in 0..rng.below(4) {
            messages.push(Message::text(Role::User, format!("ask {}", text(rng))));
            loop {
                let content = if rng.chance(60) {
                    text(rng)
                } else {
                    String::new()
                };
                let mut reply = Message::text(Role::Assistant, content);
                if rng.chance(30) {
                    reply.reasoning = Some(text(rng));
                }
                let mut results = Vec::new();
                for _ in 0..rng.below(3) {
                    id += 1;
                    let mut arguments = json!({"command": text(rng)});
                    if rng.chance(50) {
                        arguments["timeout"] = rng.range(1..=600).into();
                    }
                    let call = Call::shell(format!("c{id}"), arguments.to_string());
                    let result = ToolResult {
                        exit_code: Some(0),
                        ..ToolResult::new(Status::Exited)
                    };
                    results.push(Message::tool(call.id.clone(), result, text(rng)));
                    reply.tool_calls.push(call);
                }
                let done = results.is_empty() || rng.chance(30);
                messages.push(reply);
                messages.extend(results);
                if done {
                    break;
                }
            }
        }
        messages
    }

    #[test]
    fn random_conversations_read_back_unchanged() {
        fuzz!(500, |rng| {
            let messages = random(rng);
            let prompt = text(rng).replace('\r', "");
            let edit = chat(&render(&messages, &prompt), &messages).unwrap();
            assert_eq!(edit.entries, None);
            assert_eq!(edit.prompt, prompt.trim_matches('\n'));
        });
    }
    /// Whatever the user makes of the text, it reads back as a valid
    /// conversation or as a plain error, never a panic.
    #[test]
    fn edited_text_reads_back_valid_or_fails() {
        let kinds = ["user", "assistant", "thinking", "shell", "result", "user 1"];
        let kinds = [&kinds[..], &["shell {\"timeout\":5}", "result 3", "prompt"]].concat();
        fuzz!(1000, |rng| {
            let messages = random(rng);
            let text = render(&messages, "");
            let fence = text.split(' ').next().unwrap();
            let mut lines: Vec<String> = text.lines().map(Into::into).collect();
            for _ in 0..rng.range(1..=4) {
                let at = rng.below(lines.len() + 1);
                match rng.below(4) {
                    0 if at < lines.len() => {
                        lines.remove(at);
                    }
                    1 if at < lines.len() => lines.insert(at, lines[at].clone()),
                    2 if at < lines.len() => lines[at].push_str(" x"),
                    _ => lines.insert(at, format!("{fence} {}", rng.pick(&kinds))),
                }
            }
            let Ok(Edit {
                entries: Some(entries),
                ..
            }) = chat(&lines.join("\n"), &messages)
            else {
                return;
            };
            assert_eq!(entries[0], Entry::Keep(0));
            let mut kept = HashSet::new();
            let mut conversation = Vec::new();
            for entry in entries {
                match entry {
                    Entry::Keep(n) => {
                        assert!(kept.insert(n), "an original occurrence is kept once");
                        conversation.push(messages[n].clone());
                    }
                    Entry::New(message) => conversation.push(*message),
                }
            }
            let transcript =
                lh_core::conversation::Transcript::authored(conversation.iter().skip(1)).unwrap();
            assert!(transcript.pending().is_empty());
        });
    }

    #[test]
    fn a_launcher_is_one_word_per_line_and_reads_back_as_it_was_written() {
        let argv = |words: &[&str]| {
            Argv::try_from(words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>()).unwrap()
        };
        // A word may hold a space or a quote: a line ends only at a newline.
        for words in [
            &["/bin/sh", "-c"][..],
            &["ssh", "-T", "box 1"][..],
            &["sh", "-c", "cd /srv && exec \"$@\"", "sh", "bash", "-c"][..],
        ] {
            let text = super::launcher(&argv(words));
            assert_eq!(text.lines().collect::<Vec<_>>(), words);
            assert_eq!(super::argv(&text).unwrap(), argv(words));
        }
        // A word holding a line break cannot round-trip: the editor shows two
        // words and lh would run something else, so `/environment` refuses it.
        let split = argv(&["/bin/sh", "a\nb"]);
        assert_ne!(super::argv(&super::launcher(&split)).unwrap(), split);
        // Empty lines are dropped, as a trailing newline leaves one.
        let read = super::argv("env\n\n-C\n/srv\n").unwrap();
        assert_eq!(read, argv(&["env", "-C", "/srv"]));
        // No program, a NUL, and more bytes than a record keeps are refused.
        for bad in ["", "\n\n", "/bin/sh\nbad\0arg", "/bin/sh\n"] {
            let fits = super::argv(bad).is_ok();
            assert_eq!(fits, bad == "/bin/sh\n", "{bad:?}");
        }
        let long = |n| format!("/bin/sh\n{}", "a".repeat(n));
        let over = super::argv(&long(lh_core::argv::LAUNCHER_LIMIT));
        assert_eq!(over.unwrap_err().name(), "InvalidArgv");
        assert!(super::argv(&long(lh_core::argv::LAUNCHER_LIMIT - 8)).is_ok());
    }
}
