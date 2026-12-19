/// A reply as the provider sent it. Only the endpoint and wire that wrote it
/// may read it back.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Replay {
    pub output: Vec<Value>,
    /// Where it came from. The decoder sets the wire; the endpoint and model
    /// are set as the reply is recorded.
    pub endpoint: String,
    pub wire: Wire,
    pub model: String,
    /// The hash of all the request sent before this reply, where the wire
    /// checks signed thinking against it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Chat only: the field the server streamed this reply's reasoning text
    /// in, which is the one it reads the text back under. `None` when the
    /// reply carried no text, or only structured details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_field: Option<ReasoningField>,
}
impl Replay {
    /// `output` as `wire` decoded it, before it is recorded.
    pub fn new(wire: Wire, output: Vec<Value>) -> Self {
        Self {
            output,
            endpoint: String::new(),
            wire,
            model: String::new(),
            prefix: None,
            reasoning_field: None,
        }
    }
}
/// The name a Chat Completions server streams a reply's reasoning text in, and
/// reads it back under. Servers disagree: some read only `reasoning_content`
/// and ignore text sent as `reasoning`, so a reply records the name it saw.
/// Only names seen in the wild are representable: the name becomes a key in a
/// request, and no free string may become one.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningField {
    /// `reasoning`, the name most OpenAI-compatible servers use.
    Reasoning,
    /// `reasoning_content`, which some servers use instead.
    ReasoningContent,
}
impl ReasoningField {
    /// The key its JSON carries.
    pub fn key(self) -> &'static str {
        match self {
            Self::Reasoning => "reasoning",
            Self::ReasoningContent => "reasoning_content",
        }
    }
}
/// One message of a conversation, by who said it: what each may hold is the
/// shape of its own kind, so a result without its call's ID, a note with
/// files or a system message with reasoning is never made. A log writes it
/// flat, under its `role`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(try_from = "Written", into = "Written")]
pub enum Message {
    /// What the conversation runs under.
    System(String),
    /// What somebody sent.
    User(User),
    /// What the harness says in the conversation of what it works with: a
    /// user message nobody sent, and never user authority.
    Note(String),
    /// What a model replied.
    Assistant(Assistant),
    /// A summary-only compaction checkpoint: an assistant message, framed for
    /// continuation only on the wire.
    Checkpoint(String),
    /// What happened to one call.
    Tool(ToolMessage),
}
/// What somebody sent: their text, and the files sent along.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct User {
    pub content: String,
    /// Files the model looks at, stored in the session directory.
    pub files: Vec<Media>,
    /// The bytes of `content` their sender wrote, when files sent along
    /// follow them. Never sent: the model reads all of `content`, and a view
    /// shows whose part is whose.
    pub own: Option<usize>,
}
/// What a model replied: its text, its calls, or its reasoning alone.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Assistant {
    pub content: Option<String>,
    /// The readable reasoning, on every wire. Chat's trace as streamed,
    /// Claude's thinking, or Responses' summary; `None` when there is none
    /// or the provider hid it. The user may edit it.
    pub reasoning: Option<String>,
    pub tool_calls: Vec<Call>,
    /// The seal, what the provider needs back as it came. Responses' output
    /// items, Claude's content blocks, or chat's `reasoning_details`, call
    /// `extra_content`, and the field its reasoning text was streamed in. It
    /// goes back only while it still says what the message does (see
    /// `Wire::request`).
    pub provider_state: Option<Replay>,
}
/// What happened to one call, as the model reads it and as the harness
/// keeps it.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolMessage {
    pub tool_call_id: String,
    /// Never sent; the model reads `content`, which says the same in words.
    pub result: ToolResult,
    pub content: String,
    /// Files the model looks at, stored in the session directory.
    pub files: Vec<Media>,
}
/// Harness framing of a written message, never user authority.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Prompt {
    /// A summary-only checkpoint, framed for continuation on the wire.
    Checkpoint,
    /// What the conversation works with, said in it by the harness (`told`).
    Note,
}
/// A message as a log writes it: every field any kind has, beside the role
/// that says which of them it may have.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Written {
    role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<Call>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider_state: Option<Replay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<ToolResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<Prompt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    files: Vec<Media>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    own: Option<usize>,
}
impl Written {
    fn of(role: Role) -> Self {
        Self {
            role,
            content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            reasoning: None,
            provider_state: None,
            result: None,
            prompt: None,
            files: Vec::new(),
            own: None,
        }
    }
}
impl TryFrom<Written> for Message {
    type Error = String;

    fn try_from(written: Written) -> std::result::Result<Self, String> {
        let Written {
            role,
            content,
            tool_calls,
            tool_call_id,
            reasoning,
            provider_state,
            result,
            prompt,
            files,
            own,
        } = written;

        // What only a reply has, what only a result has, and what only what
        // somebody sent has: each kind below says which of them it is without.
        let replied = !tool_calls.is_empty() || reasoning.is_some() || provider_state.is_some();
        let answered = tool_call_id.is_some() || result.is_some();
        let sent = !files.is_empty() || own.is_some();
        let text = |content: Option<String>, kind: &str| {
            content.ok_or(format!("{kind} message has no content"))
        };
        let only = |kind: &str, others: bool| match others {
            true => Err(format!("{kind} message holds what is another kind's")),
            false => Ok(()),
        };

        match (role, prompt) {
            (Role::System, None) => {
                only("a system", replied || answered || sent)?;
                Ok(Self::System(text(content, "a system")?))
            }
            (Role::User, None) => {
                only("a user", replied || answered)?;
                Ok(Self::User(User {
                    content: text(content, "a user")?,
                    files,
                    own,
                }))
            }
            (Role::User, Some(Prompt::Note)) => {
                only("a note", replied || answered || sent)?;
                Ok(Self::Note(text(content, "a note")?))
            }
            (Role::Assistant, None) => {
                only("an assistant", answered || sent)?;
                Ok(Self::Assistant(Assistant {
                    content,
                    reasoning,
                    tool_calls,
                    provider_state,
                }))
            }
            (Role::Assistant, Some(Prompt::Checkpoint)) => {
                only("a checkpoint", replied || answered || sent)?;
                Ok(Self::Checkpoint(text(content, "a checkpoint")?))
            }
            (Role::Tool, None) => {
                only("a tool", replied || own.is_some())?;
                let (Some(tool_call_id), Some(result)) = (tool_call_id, result) else {
                    return Err("a tool message has the ID of its call and a result".into());
                };
                Ok(Self::Tool(ToolMessage {
                    tool_call_id,
                    result,
                    content: text(content, "a tool")?,
                    files,
                }))
            }
            (role, Some(prompt)) => Err(format!("a {role:?} message is no {prompt:?}")),
        }
    }
}
impl From<Message> for Written {
    fn from(message: Message) -> Self {
        match message {
            Message::System(content) => Self {
                content: Some(content),
                ..Self::of(Role::System)
            },
            Message::User(user) => Self {
                content: Some(user.content),
                files: user.files,
                own: user.own,
                ..Self::of(Role::User)
            },
            Message::Note(content) => Self {
                content: Some(content),
                prompt: Some(Prompt::Note),
                ..Self::of(Role::User)
            },
            Message::Assistant(assistant) => Self {
                content: assistant.content,
                reasoning: assistant.reasoning,
                tool_calls: assistant.tool_calls,
                provider_state: assistant.provider_state,
                ..Self::of(Role::Assistant)
            },
            Message::Checkpoint(content) => Self {
                content: Some(content),
                prompt: Some(Prompt::Checkpoint),
                ..Self::of(Role::Assistant)
            },
            Message::Tool(tool) => Self {
                content: Some(tool.content),
                tool_call_id: Some(tool.tool_call_id),
                result: Some(tool.result),
                files: tool.files,
                ..Self::of(Role::Tool)
            },
        }
    }
}
impl From<User> for Message {
    fn from(user: User) -> Self {
        Self::User(user)
    }
}
impl From<Assistant> for Message {
    fn from(assistant: Assistant) -> Self {
        Self::Assistant(assistant)
    }
}
impl From<ToolMessage> for Message {
    fn from(tool: ToolMessage) -> Self {
        Self::Tool(tool)
    }
}
impl User {
    /// What the sender wrote of the text: all of it unless files sent along
    /// follow their part.
    pub fn written(&self) -> &str {
        Message::written(&self.content, self.own)
    }
}
impl ToolMessage {
    /// The result of the call `id`, with no files to look at.
    pub fn new(id: String, result: ToolResult, content: String) -> Self {
        Self {
            tool_call_id: id,
            result,
            content,
            files: Vec::new(),
        }
    }
}
impl Assistant {
    /// A reply of text alone.
    pub fn text(content: String) -> Self {
        Self {
            content: Some(content),
            ..Self::default()
        }
    }
}
impl Message {
    pub fn system(content: String) -> Self {
        Self::System(content)
    }
    /// What somebody sent, with no files along.
    pub fn user(content: String) -> Self {
        Self::User(User {
            content,
            ..User::default()
        })
    }
    /// A reply of text alone.
    pub fn assistant(content: String) -> Self {
        Self::Assistant(Assistant::text(content))
    }
    /// What the harness says in the conversation of what it works with.
    pub fn note(text: String) -> Self {
        Self::Note(text)
    }
    /// The result of the call `id`, with no files to look at.
    pub fn tool(id: String, result: ToolResult, content: String) -> Self {
        Self::Tool(ToolMessage::new(id, result, content))
    }
    /// The role a provider reads it under: a note is a user's, and a
    /// checkpoint an assistant's.
    pub fn role(&self) -> Role {
        match self {
            Self::System(_) => Role::System,
            Self::User(_) | Self::Note(_) => Role::User,
            Self::Assistant(_) | Self::Checkpoint(_) => Role::Assistant,
            Self::Tool(_) => Role::Tool,
        }
    }
    /// Its text, which only a reply may be without.
    pub fn content(&self) -> Option<&str> {
        match self {
            Self::System(content) | Self::Note(content) | Self::Checkpoint(content) => {
                Some(content)
            }
            Self::User(user) => Some(&user.content),
            Self::Assistant(assistant) => assistant.content.as_deref(),
            Self::Tool(tool) => Some(&tool.content),
        }
    }
    /// The files the model looks at: those somebody sent, or a call showed.
    pub fn files(&self) -> &[Media] {
        match self {
            Self::User(user) => &user.files,
            Self::Tool(tool) => &tool.files,
            _ => &[],
        }
    }
    /// The text and the files of a kind that may hold files, to change.
    pub fn attached_mut(&mut self) -> Option<(&mut String, &mut Vec<Media>)> {
        match self {
            Self::User(user) => Some((&mut user.content, &mut user.files)),
            Self::Tool(tool) => Some((&mut tool.content, &mut tool.files)),
            _ => None,
        }
    }
    /// The calls a reply made.
    pub fn tool_calls(&self) -> &[Call] {
        match self {
            Self::Assistant(assistant) => &assistant.tool_calls,
            _ => &[],
        }
    }
    /// The readable reasoning of a reply.
    pub fn reasoning(&self) -> Option<&str> {
        match self {
            Self::Assistant(assistant) => assistant.reasoning.as_deref(),
            _ => None,
        }
    }
    /// What a reply's provider needs back as it came.
    pub fn provider_state(&self) -> Option<&Replay> {
        match self {
            Self::Assistant(assistant) => assistant.provider_state.as_ref(),
            _ => None,
        }
    }
    /// What happened to the call a result answers.
    pub fn result(&self) -> Option<&ToolResult> {
        match self {
            Self::Tool(tool) => Some(&tool.result),
            _ => None,
        }
    }
    /// The ID of the call a result answers.
    pub fn tool_call_id(&self) -> Option<&str> {
        match self {
            Self::Tool(tool) => Some(&tool.tool_call_id),
            _ => None,
        }
    }
    /// The bytes of its text its sender wrote, when files sent along follow
    /// them.
    pub fn own(&self) -> Option<usize> {
        match self {
            Self::User(user) => user.own,
            _ => None,
        }
    }
    /// Whether somebody sent it: a prompt, and no note.
    pub fn typed(&self) -> bool {
        matches!(self, Self::User(_))
    }
    /// What the sender wrote of `text`, which `own` bytes of are theirs:
    /// all of it when that is no place in it.
    pub fn written(text: &str, own: Option<usize>) -> &str {
        own.and_then(|own| text.get(..own)).unwrap_or(text)
    }
}
/// What a log writes the end of a call under: the name of each `End`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Exited,
    Signaled,
    Timeout,
    Cancelled,
    Limit,
    Failed,
    Interrupted,
    Skipped,
    Edited,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Skip {
    Denied,
    Declined,
    ApprovalRequired,
    /// The turn stopped before it ran.
    NotRun,
    Invalid,
}
/// Why the executor stopped short, in `error`. The last two stop the batch:
/// the harness lost the output or the processes.
pub const SPAWN_FAILED: &str = "SpawnFailed";
pub const CAPTURE_FAILED: &str = "CaptureFailed";
pub const CLEANUP_FAILED: &str = "CleanupFailed";
/// An MCP server did not start or answer as MCP says; the text says how.
pub const SERVER_FAILED: &str = "ServerFailed";
/// What happened to one call, kept beside the text the model reads. A log
/// writes it flat, its end under `status` and the fields that end has.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(try_from = "WrittenResult", into = "WrittenResult")]
pub struct ToolResult {
    pub end: End,
    /// Bytes of output the call produced.
    pub output_bytes: usize,
    /// Wall-clock milliseconds the call took, when it ran.
    pub elapsed_ms: Option<u64>,
    /// When the call began, on the wall clock.
    pub started_ms: Option<crate::time::Wall>,
    /// The call's primary value, when it produced one.
    pub value: Option<crate::value::Ref>,
    /// Its other values by name: `stderr`, a content block.
    pub parts: Vec<crate::value::Part>,
    /// The name `store` bound to `value`. A result without a value binds none.
    pub bound: Option<String>,
}
/// How a call ended, with what only that end has. The first six come from
/// the executor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    /// Its program ran to its end and gave `code`. `refused` says why what
    /// it gave is no file, where the call was to show one.
    Exited { code: i32, refused: Option<String> },
    /// A signal ended its program.
    Signaled { signal: i32 },
    Timeout { exit: Option<Exit> },
    Cancelled { exit: Option<Exit> },
    /// Stopped at a size limit.
    Limit { limit: Limit, exit: Option<Exit> },
    /// The shell failed to start, or the harness failed before or while
    /// running it; `error` names the cause.
    Failed { error: String, exit: Option<Exit> },
    /// The process stopped while the call was pending. It may have run.
    Interrupted,
    /// It did not run, for the `reason`. `why` is what a deny's program or
    /// the user who declined said, or what an invalid call cannot run for.
    Skipped { reason: Skip, why: Option<String> },
    /// The user wrote or changed this result.
    Edited,
}
/// How the program of a call that was stopped ended, where that was seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}
/// The size limit a call stopped at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Output,
    File,
}
impl Limit {
    const ALL: [Self; 2] = [Self::Output, Self::File];

    /// The name a log writes it under.
    pub fn name(self) -> &'static str {
        match self {
            Self::Output => "OutputLimit",
            Self::File => "FileLimit",
        }
    }
}
impl End {
    /// The end of a program that ran to its end and gave `code`.
    pub fn exited(code: i32) -> Self {
        Self::Exited {
            code,
            refused: None,
        }
    }
    /// The status a log writes it under.
    pub fn status(&self) -> Status {
        match self {
            Self::Exited { .. } => Status::Exited,
            Self::Signaled { .. } => Status::Signaled,
            Self::Timeout { .. } => Status::Timeout,
            Self::Cancelled { .. } => Status::Cancelled,
            Self::Limit { .. } => Status::Limit,
            Self::Failed { .. } => Status::Failed,
            Self::Interrupted => Status::Interrupted,
            Self::Skipped { .. } => Status::Skipped,
            Self::Edited => Status::Edited,
        }
    }
    /// The reason it did not run for, where it did not.
    pub fn skip(&self) -> Option<Skip> {
        match self {
            Self::Skipped { reason, .. } => Some(*reason),
            _ => None,
        }
    }
    /// How its program ended, where one was waited for.
    pub fn exit(&self) -> Option<Exit> {
        match self {
            Self::Exited { code, .. } => Some(Exit::Code(*code)),
            Self::Signaled { signal } => Some(Exit::Signal(*signal)),
            Self::Timeout { exit }
            | Self::Cancelled { exit }
            | Self::Limit { exit, .. }
            | Self::Failed { exit, .. } => *exit,
            Self::Interrupted | Self::Skipped { .. } | Self::Edited => None,
        }
    }
}
/// A result as a log writes it: every field any end has, beside the status
/// that says which of them it may have.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WrittenResult {
    status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<Skip>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signal: Option<i32>,
    #[serde(default, skip_serializing_if = "is_zero")]
    output_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_ms: Option<crate::time::Wall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<crate::value::Ref>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parts: Vec<crate::value::Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound: Option<String>,
}
fn is_zero(count: &usize) -> bool {
    *count == 0
}
impl TryFrom<WrittenResult> for ToolResult {
    type Error = String;

    fn try_from(written: WrittenResult) -> std::result::Result<Self, String> {
        let WrittenResult {
            status,
            reason,
            exit_code,
            signal,
            output_bytes,
            elapsed_ms,
            error,
            started_ms,
            value,
            parts,
            bound,
        } = written;

        let other = || format!("a {status:?} result holds what is another end's");
        // How a stopped program ended: by a code or by a signal, never both.
        let exit = match (exit_code, signal) {
            (Some(_), Some(_)) => return Err(other()),
            (Some(code), None) => Some(Exit::Code(code)),
            (None, Some(signal)) => Some(Exit::Signal(signal)),
            (None, None) => None,
        };
        let end = match (status, reason, exit, error) {
            (Status::Exited, None, Some(Exit::Code(code)), refused) => {
                End::Exited { code, refused }
            }
            (Status::Signaled, None, Some(Exit::Signal(signal)), None) => {
                End::Signaled { signal }
            }
            (Status::Timeout, None, exit, None) => End::Timeout { exit },
            (Status::Cancelled, None, exit, None) => End::Cancelled { exit },
            (Status::Limit, None, exit, Some(name)) => {
                let limit = Limit::ALL.into_iter().find(|limit| limit.name() == name);
                let limit = limit.ok_or(format!("{name:?} is no limit"))?;

                End::Limit { limit, exit }
            }
            (Status::Failed, None, exit, Some(error)) => End::Failed { error, exit },
            (Status::Interrupted, None, None, None) => End::Interrupted,
            (Status::Skipped, Some(reason), None, why) => End::Skipped { reason, why },
            (Status::Edited, None, None, None) => End::Edited,
            _ => return Err(other()),
        };

        Ok(Self {
            end,
            output_bytes,
            elapsed_ms,
            started_ms,
            value,
            parts,
            bound,
        })
    }
}
impl From<ToolResult> for WrittenResult {
    fn from(result: ToolResult) -> Self {
        let status = result.end.status();
        let (exit_code, signal) = match result.end.exit() {
            Some(Exit::Code(code)) => (Some(code), None),
            Some(Exit::Signal(signal)) => (None, Some(signal)),
            None => (None, None),
        };
        let (reason, error) = match result.end {
            End::Exited { refused, .. } => (None, refused),
            End::Limit { limit, .. } => (None, Some(limit.name().into())),
            End::Failed { error, .. } => (None, Some(error)),
            End::Skipped { reason, why } => (Some(reason), why),
            End::Signaled { .. }
            | End::Timeout { .. }
            | End::Cancelled { .. }
            | End::Interrupted
            | End::Edited => (None, None),
        };

        Self {
            status,
            reason,
            exit_code,
            signal,
            output_bytes: result.output_bytes,
            elapsed_ms: result.elapsed_ms,
            error,
            started_ms: result.started_ms,
            value: result.value,
            parts: result.parts,
            bound: result.bound,
        }
    }
}
impl ToolResult {
    /// A result that ended as `end`, with no output and no value.
    pub fn new(end: End) -> Self {
        Self {
            end,
            output_bytes: 0,
            elapsed_ms: None,
            started_ms: None,
            value: None,
            parts: Vec::new(),
            bound: None,
        }
    }
    /// A result whose program ran to its end and gave `code`.
    pub fn exited(code: i32) -> Self {
        Self::new(End::exited(code))
    }
    /// Whether the values this result names may be recorded: each valid, and
    /// a bound name only with a value to bind.
    pub fn values_valid(&self) -> bool {
        let value = self.value.as_ref().is_none_or(crate::value::Ref::valid);
        let bound = match &self.bound {
            Some(name) => self.value.is_some() && store_named(name),
            None => true,
        };

        value && bound && crate::value::valid_parts(&self.parts)
    }
    pub fn skipped(reason: Skip, why: Option<String>) -> Self {
        Self::new(End::Skipped { reason, why })
    }
    pub fn invalid(why: &str) -> Self {
        let why = text::prefix(why, REASON_LIMIT).into();

        Self::skipped(Skip::Invalid, Some(why))
    }
    /// Why a batch stops after a call that ended like this: the user stopped
    /// it, or the harness lost its output or processes. Anything else, a
    /// timeout included, goes back to the model.
    pub fn stop(&self) -> Option<Error> {
        match &self.end {
            End::Cancelled { .. } => Some(Error::new(Error::CANCELLED)),
            End::Failed { error, .. } => match error.as_str() {
                CAPTURE_FAILED => Some(Error::new(CAPTURE_FAILED)),
                CLEANUP_FAILED => Some(Error::new(CLEANUP_FAILED)),
                _ => None,
            },
            _ => None,
        }
    }
    /// The first line the model reads: what happened, in words.
    pub fn headline(&self) -> String {
        match &self.end {
            End::Exited { code, .. } => format!("exit {code}"),
            End::Signaled { signal } => format!("killed by signal {signal}"),
            End::Cancelled { .. } => "cancelled by the user".into(),
            End::Timeout { .. } => "timed out".into(),
            End::Limit { limit, .. } => match limit {
                Limit::File => format!(
                    "stopped: the file passed {} MiB",
                    media::FILE_LIMIT / (1024 * 1024)
                ),
                Limit::Output => format!(
                    "stopped: output passed {} MiB",
                    OUTPUT_LIMIT / (1024 * 1024)
                ),
            },
            End::Failed { error, .. } => match error.as_str() {
                SPAWN_FAILED => "the shell failed to start".into(),
                CAPTURE_FAILED => "reading the output failed".into(),
                CLEANUP_FAILED => "stopping the process group failed".into(),
                SERVER_FAILED => "the MCP server failed".into(),
                error => format!("failed: {error}"),
            },
            End::Interrupted => {
                "interrupted: the harness stopped while this call was pending; it may have run"
                    .into()
            }
            End::Skipped { reason, why } => match (reason, why) {
                (Skip::Denied, Some(why)) => format!("not run: denied by policy: {why}"),
                (Skip::Denied, None) => "not run: denied by policy".into(),
                (Skip::Declined, Some(note)) => format!("not run: the user declined: {note}"),
                (Skip::Declined, None) => "not run: the user declined".into(),
                (Skip::ApprovalRequired, _) => "not run: it needs the user's approval".into(),
                (Skip::Invalid, Some(why)) => format!("not run: {why}"),
                (Skip::Invalid, None) => "not run: invalid".into(),
                (Skip::NotRun, _) => "not run".into(),
            },
            End::Edited => "edited".into(),
        }
    }
}
/// The shell call's arguments; a missing `timeout` means the default.
#[derive(Debug)]
pub struct Arguments {
    pub command: Option<String>,
    pub timeout: Option<Timeout>,
    /// What this call reads: one or more stored outputs, attachments or
    /// mounted files, in order. With `command` they are concatenated into
    /// its stdin; alone they are the call's result.
    pub read: Vec<String>,
    /// The name the whole output is stored under, instead of being read.
    pub store: Option<String>,
    /// Stdout is a file to look at.
    pub view: bool,
}
/// The `mcp` call's arguments: which server, and what is asked of it.
#[derive(Debug)]
pub struct McpArguments {
    pub server: String,
    pub ask: McpAsk,
    pub timeout: Option<u32>,
    pub store: Option<String>,
}
/// What an `mcp` call asks of its server, as the model wrote it: `server`
/// alone lists its tools, `tool` calls one, and `schema` describes one
/// instead of calling it. Whoever acts on a call reads this and nothing
/// else, so what is approved, what is recorded and what runs are one thing.
#[derive(Debug, Clone, PartialEq)]
pub enum McpAsk {
    /// Its tools, listed.
    List,
    /// What one tool takes.
    Describe { tool: String },
    /// One tool, called.
    Call { tool: String, arguments: McpInput },
}
/// The arguments a tool is called with.
#[derive(Debug, Clone, PartialEq)]
pub enum McpInput {
    /// As the call gave them: none named is `{}`.
    Given(Map<String, Value>),
    /// As one stored value or mounted file holds them.
    From(String),
}
impl McpArguments {
    /// Whether the call only asks what the server offers: a list or a
    /// describe runs unasked unless a rule matches, and starts nothing.
    pub fn discovery(&self) -> bool {
        matches!(self.ask, McpAsk::List | McpAsk::Describe { .. })
    }
    /// The tool it names, to describe or to call.
    pub fn tool(&self) -> Option<&str> {
        match &self.ask {
            McpAsk::List => None,
            McpAsk::Describe { tool } | McpAsk::Call { tool, .. } => Some(tool),
        }
    }
    /// The arguments a call gave, where it gave any.
    pub fn given(&self) -> Option<&Map<String, Value>> {
        match &self.ask {
            McpAsk::Call {
                arguments: McpInput::Given(given),
                ..
            } if !given.is_empty() => Some(given),
            _ => None,
        }
    }
    /// The stored value or mounted file that holds a call's arguments.
    pub fn from(&self) -> Option<&str> {
        match &self.ask {
            McpAsk::Call {
                arguments: McpInput::From(from),
                ..
            } => Some(from),
            _ => None,
        }
    }
}
/// `SERVER TOOL ARGUMENTS`, or `SERVER TOOL < "NAME"` when `from` holds the
/// arguments.
pub fn mcp_line(
    server: &str,
    tool: Option<&str>,
    arguments: Option<&Map<String, Value>>,
    load: Option<&str>,
) -> String {
    let mut text = server.to_owned();
    if let Some(tool) = tool {
        text = text + " " + tool;
    }
    if let Some(arguments) = arguments {
        text = text + " " + &Value::Object(arguments.clone()).to_string();
    }
    if let Some(load) = load {
        text += &format!(" < {load:?}");
    }
    text
}
/// The `agent` call's arguments: what it does.
#[derive(Clone, Debug)]
pub struct AgentArguments {
    pub action: AgentAction,
}
#[derive(Clone, Debug, PartialEq)]
pub enum AgentAction {
    /// Start the child `name` with `profile`, or send it the next message.
    /// `attach` is added to the prompt.
    Send {
        name: String,
        profile: Option<String>,
        prompt: String,
        attach: Option<String>,
    },
    /// Stop the child's current turn.
    Stop { name: String },
}
/// An `agent` call in one line, for people.
pub fn agent_text(action: &AgentAction) -> String {
    match action {
        AgentAction::Send {
            name,
            profile,
            prompt,
            ..
        } => {
            let profile = profile
                .as_ref()
                .map_or(String::new(), |p| format!(" ({p})"));
            format!("{name}{profile}: {}", text::prefix(prompt, 200))
        }
        AgentAction::Stop { name } => format!("stop {name}"),
    }
}
/// A call's arguments, by its tool.
#[derive(Debug)]
pub enum Tool {
    Shell(Arguments),
    Mcp(McpArguments),
    Agent(AgentArguments),
}
pub fn validate_calls(calls: &[Call]) -> Result<()> {
    if calls.len() > CALL_LIMIT {
        return Err(Error::new("ToolLimit"));
    }
    let mut ids = HashSet::new();
    for call in calls {
        call.validate()?;
        if !ids.insert(&call.id) {
            return Err(Error::new("DuplicateToolCall"));
        }
    }
    Ok(())
}
/// Checks each message against those before it: results follow their calls
/// in order, and call IDs are never reused. A failed push changes nothing.
#[derive(Default)]
pub struct Transcript {
    pending: VecDeque<String>,
    ids: HashSet<String>,
}
impl Transcript {
    /// The transcript `messages` make: their results answer the calls before
    /// them, and no call ID is used twice. What it holds unanswered is
    /// `pending`.
    pub fn new<'a>(messages: impl IntoIterator<Item = &'a Message>) -> Result<Self> {
        let mut transcript = Self::default();
        for message in messages {
            transcript.push(message)?;
        }
        Ok(transcript)
    }
    /// The transcript a request can send: every result answers the call at
    /// the front, and no call is left unanswered.
    pub fn sendable<'a>(messages: impl IntoIterator<Item = &'a Message>) -> Result<Self> {
        let transcript = Self::new(messages)?;
        if transcript.pending.is_empty() {
            Ok(transcript)
        } else {
            Err(Error::new("InvalidTranscript"))
        }
    }
    /// Calls of the last assistant message that have no result yet.
    pub fn pending(&self) -> &VecDeque<String> {
        &self.pending
    }
    pub(crate) fn push(&mut self, message: &Message) -> Result<()> {
        self.check(message)?;
        self.commit(message);
        Ok(())
    }
    /// Takes a message `check` took.
    pub fn commit(&mut self, message: &Message) {
        if matches!(message, Message::Tool(_)) {
            self.pending.pop_front();
        }
        for call in message.tool_calls() {
            self.ids.insert(call.id.clone());
            self.pending.push_back(call.id.clone());
        }
    }
    /// Whether `message` may come next. Which fields it has is its kind's;
    /// how much of them, and what it follows, is checked here.
    pub fn check(&self, message: &Message) -> Result<()> {
        let invalid = || Error::new("InvalidTranscript");
        if message.files().len() > crate::media::FILES_LIMIT {
            return Err(invalid());
        }
        match message {
            Message::Assistant(reply) => self.check_reply(reply),
            Message::Tool(tool) => {
                if !text::valid(&tool.tool_call_id, 256) {
                    return Err(invalid());
                }
                let expected = (self.pending.front()).ok_or(Error::new("UnexpectedToolResult"))?;
                match &tool.tool_call_id == expected {
                    true => Ok(()),
                    false => Err(invalid()),
                }
            }
            _ if self.pending.is_empty() => Ok(()),
            _ => Err(invalid()),
        }
    }
    /// Whether `reply` may come next: it says something, text, a call, or
    /// its reasoning; no call before it waits for a result; and its calls
    /// are valid, under IDs no call had.
    pub fn check_reply(&self, reply: &Assistant) -> Result<()> {
        let reasoning = reply.reasoning.as_ref();
        if reasoning.is_some_and(|text| text.len() > TEXT_LIMIT) {
            return Err(Error::new("ResponseLimit"));
        }
        let silent =
            reply.content.is_none() && reply.tool_calls.is_empty() && reasoning.is_none();
        if silent || !self.pending.is_empty() {
            return Err(Error::new("InvalidTranscript"));
        }
        validate_calls(&reply.tool_calls)?;
        if (reply.tool_calls.iter()).any(|call| self.ids.contains(&call.id)) {
            return Err(Error::new("DuplicateToolCall"));
        }
        Ok(())
    }
}
/// The shell tool `name`: `text`, then `mounted`, what `read` names under the
/// mounts, then what the user sees of each call and how many calls run in
/// one reply.
/// `timeout` is the default time limit, in seconds, that a call's own
/// `timeout` overrides. `view` is offered only with `media`, the types the
/// model takes, and names only those.
pub fn shell_schema(
    name: &str,
    text: &str,
    timeout: Timeout,
    max_timeout: Timeout,
    media: &[Kind],
    mounted: &str,
    input: crate::argv::InputMode,
) -> Value {
    let seen = format!(
        "The user sees each command and how it ended, not its output. \
         At most {CALL_LIMIT} calls per reply."
    );
    let description = match mounted.trim_end() {
        "" => format!("{} {seen}", text.trim_end()),
        mounted => format!("{}\n\n{mounted}\n\n{seen}", text.trim_end()),
    };

    let read = match input {
        crate::argv::InputMode::Arg => {
            "One stored output's name or number, an attachment's name, or a mount's name and a path in it, as `notes/plan.md` for plan.md in the mount notes; \
             a directory is its list, `/log` this session's full JSONL log (including pre-compaction history), and `/` the list of all of these. \
             Or an array of 1 to 16 of these: they are concatenated in order with a name header before each, so one command can filter several at once. \
             With command: that command's stdin; without command: the call's result. \
             An earlier call in the reply may store it."
        }
        crate::argv::InputMode::Stdin => {
            "One stored output's name or number, an attachment's name, or a mount's name and a path in it, as `notes/plan.md` for plan.md in the mount notes; \
             a directory is its list, `/log` this session's full JSONL log (including pre-compaction history), and `/` the list of all of these. \
             Or an array of 1 to 16 of these: they are concatenated in order with a name header before each, so one command can filter several at once. \
             Without command only: the call's result (commands use stdin). \
             An earlier call in the reply may store it."
        }
    };
    let limit = match max_timeout {
        Timeout::Unlimited => {
            let default = match timeout {
                Timeout::Unlimited => "no limit".into(),
                Timeout::Seconds(seconds) => seconds.to_string(),
            };
            let says = format!(
                "Seconds before the call is stopped (0 for no limit); default {default}."
            );
            json!({"type":"integer","minimum":0,"description":says})
        }
        Timeout::Seconds(most) => {
            let default = u32::from(timeout);
            let says = format!("Seconds before the call is stopped; default {default}.");
            json!({"type":"integer","minimum":1,"maximum":most,"description":says})
        }
    };
    let view = media.first().map(|first| {
        let image = media.iter().find(|kind| kind.pixels());
        let (names, ext) = (media::names(media), image.unwrap_or(first).extension());
        let mut view = format!(
            "true: stdout is one {names} file for you to see, e.g. `cat chart.{ext}`; \
             convert others in the command, e.g. `magick photo.heic {ext}:-`. Stderr \
             stays text."
        );
        if image.is_some() {
            view += " Cost grows with pixels: downscale unless detail matters.";
        }
        if media.contains(&Kind::Pdf) {
            view += " PDF cost grows with pages: send only those needed.";
        }
        json!({"type":"boolean","description":view})
    });
    let properties = ShellFields {
        command: Some(json!({"type":"string","description":"Shell code for one step."})),
        timeout: Some(limit),
        read: Some(json!({
            "anyOf":[
                {"type":"string"},
                {"type":"array","items":{"type":"string"},"maxItems":crate::value::LOADS_LIMIT},
            ],
            "description":read,
        })),
        store: Some(stores()),
        view,
    };
    json!({"name":name,"description":description,"parameters":{
        "type":"object",
        "properties":properties.properties(),
        "required":[],
        "additionalProperties":false,
    }})
}
/// What a conversation is told of one tool, in one line: for a shell,
/// what its commands run through; for `mcp`, its servers; for `agent`,
/// the profiles a child may run with. `before` is what the conversation
/// said of the tool last, when that holds no longer.
///
/// No description says any of this. A description is its profile's alone,
/// the same bytes for every conversation of the profile and for as long as
/// one lasts; what a conversation works with is said in it, where it
/// begins and where it changes, and what the model made before a change is
/// still where it was made.
///
/// Measured for a shell that changed (X100, when a session had one shell
/// and the line began "the session's shell changed"): without the line no
/// run of eight began in the right place and three of five left a file in
/// the wrong one; with it five of ten began right, one left a file, and a
/// task took 2.5 requests for 4.1.
pub fn told(before: Option<&Fact>, now: &Fact) -> String {
    let how = |input: &InputMode| match input {
        InputMode::Arg => "as the last argument of",
        InputMode::Stdin => "on stdin of",
    };

    match (now, before) {
        (Fact::Servers(now), None) => format!("[`mcp` servers: {now}]"),
        (Fact::Servers(now), Some(_)) => format!("[`mcp` servers from now on: {now}]"),

        (Fact::Profiles(now), None) => format!("[`agent` profiles: {now}]"),
        (Fact::Profiles(now), Some(_)) => format!("[`agent` profiles from now on: {now}]"),

        (Fact::Shell(name, now), Some(Fact::Shell(_, before))) => format!(
            "[the tool `{name}` changed: commands ran {} `{}` \
             until now, and run {} `{}` from now on]",
            how(&before.input),
            before.through,
            how(&now.input),
            now.through
        ),
        // What was said last is of a tool that is no shell: of this one
        // nothing was said.
        (Fact::Shell(name, now), _) => format!(
            "[`{name}`: commands run {} `{}`]",
            how(&now.input),
            now.through
        ),
    }
}
/// What a conversation is told it works with, of one tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fact {
    /// The servers of `mcp`, listed.
    Servers(String),
    /// The profiles a child of `agent` may run with, listed.
    Profiles(String),
    /// How the shell of this name runs a command.
    Shell(String, Runs),
}
/// How a shell runs a command, as a conversation is told it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Runs {
    /// What the command runs through: the launcher's line, the directory,
    /// and the names of the variables the shell adds.
    pub through: String,
    /// Where the command goes.
    pub input: InputMode,
}
impl Fact {
    /// What is told of `shell`. The directory is told whole: a
    /// conversation knows no host's home. A variable's value is never
    /// said, as it may hold a credential; the names are, so that a shell
    /// changed in nothing else is noticed and said too.
    pub fn shell(shell: &Shell) -> Self {
        let mut through = shell.through(None);

        if !shell.env.is_empty() {
            let names: Vec<&str> = (shell.env.keys()).map(String::as_str).collect();

            through.push_str(&format!(" (env: {})", names.join(", ")));
        }

        let input = shell.input;

        Self::Shell(shell.name.clone(), Runs { through, input })
    }
    /// The name of the tool it is of.
    pub fn tool(&self) -> &str {
        match self {
            Self::Servers(_) => Builtin::Mcp.name(),
            Self::Profiles(_) => Builtin::Agent.name(),
            Self::Shell(name, _) => name,
        }
    }
}
/// What a schema says of `store`, which is the same for every tool that
/// takes it.
fn stores() -> Value {
    let store = "Store the whole output under this name for `read`; you get only its size. \
                 Not with `view`.";
    json!({"type":"string","maxLength":NAME_LIMIT,"description":store})
}
/// The `mcp` tool: `text`. Which servers there are is the conversation's
/// to say (`told`).
pub fn mcp_schema(text: &str, timeout: u32) -> Value {
    let description = text.trim_end();
    let said = |kind: &str, description: &str| json!({"type":kind,"description":description});
    let limit = format!(
        "Seconds before the call is stopped, restarting the server; \
         default: the server's, else {timeout}."
    );
    let properties = McpFields {
        server: Some(said("string", "Server name.")),
        tool: Some(said(
            "string",
            "Tool to call; with `server` alone, its tools are listed.",
        )),
        arguments: Some(said(
            "object",
            "The tool's own arguments; leave it out for none.",
        )),
        from: Some(said(
            "string",
            "The arguments as one stored value or mount's file instead of `arguments`, \
             as `notes/args.json`.",
        )),
        schema: Some(said(
            "boolean",
            "true: return the tool's arguments schema instead of calling it.",
        )),
        timeout: Some(json!({
            "type":"integer","minimum":1,"maximum":TIMEOUT_LIMIT,"description":limit,
        })),
        store: Some(stores()),
    };
    json!({"name":Builtin::Mcp.name(),"description":description,"parameters":{
        "type":"object",
        "properties":properties.properties(),
        "required":[McpFields::NAMES.server.now],
        "additionalProperties":false,
    }})
}
/// The `agent` tool: `text`, then how many sessions of its whole tree may
/// be in a turn at once, `cap`. Which profiles a child may run with is the
/// conversation's to say (`told`). `shell` is the tool whose `read` it
/// reads as: the profile's first, when it has one.
pub fn agent_schema(text: &str, cap: u32, shell: Option<&str>) -> Value {
    let description = format!("{} At most {cap} run at once.", text.trim_end());
    let attach = match shell {
        Some(shell) => format!("Appended to the prompt; as {shell}'s `read`."),
        None => "Appended to the prompt: a stored output or a mount's file, as `notes/plan.md` for plan.md in the mount notes.".into(),
    };
    let action = "send: start or continue a child. \
                  stop: end its turn. A child's answer arrives on its own when its turn ends.";
    let said = |description: &str| json!({"type":"string","description":description});
    let properties = AgentFields {
        action: Some(json!({
            "type":"string","enum":Action::ALL.map(Action::name),"description":action,
        })),
        name: Some(json!({
            "type":"string",
            "maxLength":64,
            "description":"For send and stop: the child. A new name starts one.",
        })),
        profile: Some(said(
            "For send: a profile this session may start; needed for a new name.",
        )),
        prompt: Some(said(
            "For send: the message, complete enough to need no questions.",
        )),
        attach: Some(said(&format!("For send: {attach}"))),
    };

    json!({"name":Builtin::Agent.name(),"description":description,"parameters":{
        "type":"object",
        "properties":properties.properties(),
        "required":[AgentFields::NAMES.action.now],
        "additionalProperties":false,
    }})
}
/// Whether `messages` call `tool`: then it stays declared, as providers may
/// refuse calls to a tool they were not offered.
pub fn used(messages: &[Message], tool: Builtin) -> bool {
    let calls = messages.iter().flat_map(Message::tool_calls);
    calls.into_iter().any(|call| call.builtin() == Some(tool))
}
