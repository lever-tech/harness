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
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<Call>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Assistant messages only: the readable reasoning, on every wire. Chat's
    /// trace as streamed, Claude's thinking, or Responses' summary; `None`
    /// when there is none or the provider hid it. The user may edit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Assistant messages only: the seal, what the provider needs back as it
    /// came. Responses' output items, Claude's content blocks, or chat's
    /// `reasoning_details`, call `extra_content`, and the field its reasoning
    /// text was streamed in. It goes back only while it still says what the
    /// message does (see `Wire::request`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_state: Option<Replay>,
    /// Tool messages only: what happened to the call. Never sent; the model
    /// reads `content`, which says the same in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResult>,
    /// Harness framing, never user authority. Compaction checkpoints are
    /// assistant messages; their continuation framing is added only on wire.
    /// A note is a user message nobody sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
    /// Tool and user messages only: files the model looks at, stored in the
    /// session directory. A tool message has at most one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Media>,
    /// User messages only: the bytes of `content` their sender wrote, when
    /// files sent along follow them. Never sent: the model reads all of
    /// `content`, and a view shows whose part is whose.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<usize>,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Prompt {
    /// A summary-only checkpoint, framed for continuation on the wire.
    Checkpoint,
    /// What the conversation works with, said in it by the harness (`told`).
    Note,
}
impl Message {
    pub fn text(role: Role, content: String) -> Self {
        Self {
            role,
            content: Some(content),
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
    /// What the harness says in the conversation of what it works with.
    pub fn note(text: String) -> Self {
        Self {
            prompt: Some(Prompt::Note),
            ..Self::text(Role::User, text)
        }
    }
    /// Whether somebody sent it: a prompt, and no note.
    pub fn typed(&self) -> bool {
        self.role == Role::User && self.prompt.is_none()
    }
    /// What the sender wrote of `text`, which `own` bytes of are theirs:
    /// all of it when that is no place in it.
    pub fn written(text: &str, own: Option<usize>) -> &str {
        own.and_then(|own| text.get(..own)).unwrap_or(text)
    }
    pub fn tool(id: String, result: ToolResult, content: String) -> Self {
        Self {
            tool_call_id: Some(id),
            result: Some(result),
            ..Self::text(Role::Tool, content)
        }
    }
}
/// How a call ended. The first six come from the executor.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Exited,
    Signaled,
    Timeout,
    Cancelled,
    /// Stopped at a size limit, named in `error`: `OutputLimit` or `FileLimit`.
    Limit,
    /// The shell failed to start, or the harness failed before or while
    /// running it; `error` names the cause.
    Failed,
    /// The process stopped while the call was pending. It may have run.
    Interrupted,
    /// It did not run, for the `reason`.
    Skipped,
    /// The user wrote or changed this result.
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
/// What happened to one call, kept beside the text the model reads.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolResult {
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Skip>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// Bytes of output the call produced.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub output_bytes: usize,
    /// Wall-clock milliseconds the call took, when it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// The cause of `limit` or `failed`, or why an `invalid` call cannot run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When the call began, on the wall clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    /// The call's primary value, when it produced one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<crate::value::Ref>,
    /// Its other values by name: `stderr`, a content block.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<crate::value::Part>,
    /// The name `store` bound to `value`. A result without a value binds none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound: Option<String>,
}
fn is_zero(count: &usize) -> bool {
    *count == 0
}
impl ToolResult {
    pub fn new(status: Status) -> Self {
        Self {
            status,
            reason: None,
            exit_code: None,
            signal: None,
            output_bytes: 0,
            elapsed_ms: None,
            error: None,
            started_ms: None,
            value: None,
            parts: Vec::new(),
            bound: None,
        }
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
    pub fn skipped(reason: Skip) -> Self {
        Self {
            reason: Some(reason),
            ..Self::new(Status::Skipped)
        }
    }
    pub fn invalid(reason: &str) -> Self {
        Self {
            error: Some(text::prefix(reason, REASON_LIMIT).into()),
            ..Self::skipped(Skip::Invalid)
        }
    }
    /// Why a batch stops after a call that ended like this: the user stopped
    /// it, or the harness lost its output or processes. Anything else, a
    /// timeout included, goes back to the model.
    pub fn stop(&self) -> Option<Error> {
        match (self.status, self.error.as_deref()) {
            (Status::Cancelled, _) => Some(Error::new(Error::CANCELLED)),
            (Status::Failed, Some(CAPTURE_FAILED)) => Some(Error::new(CAPTURE_FAILED)),
            (Status::Failed, Some(CLEANUP_FAILED)) => Some(Error::new(CLEANUP_FAILED)),
            _ => None,
        }
    }
    /// The first line the model reads: what happened, in words.
    pub fn headline(&self) -> String {
        let (code, signal) = (self.exit_code.unwrap_or(-1), self.signal.unwrap_or(0));
        let error = self.error.as_deref();
        match (self.status, self.reason) {
            (Status::Exited, _) => format!("exit {code}"),
            (Status::Signaled, _) => format!("killed by signal {signal}"),
            (Status::Cancelled, _) => "cancelled by the user".into(),
            (Status::Timeout, _) => "timed out".into(),
            (Status::Limit, _) if error == Some("FileLimit") => format!(
                "stopped: the file passed {} MiB",
                media::FILE_LIMIT / (1024 * 1024)
            ),
            (Status::Limit, _) => format!(
                "stopped: output passed {} MiB",
                OUTPUT_LIMIT / (1024 * 1024)
            ),
            (Status::Failed, _) => match error {
                Some(SPAWN_FAILED) => "the shell failed to start".into(),
                Some(CAPTURE_FAILED) => "reading the output failed".into(),
                Some(CLEANUP_FAILED) => "stopping the process group failed".into(),
                Some(SERVER_FAILED) => "the MCP server failed".into(),
                _ => format!("failed: {}", error.unwrap_or("error")),
            },
            (Status::Interrupted, _) => {
                "interrupted: the harness stopped while this call was pending; it may have run"
                    .into()
            }
            (Status::Skipped, Some(Skip::Denied)) => match error {
                Some(why) => format!("not run: denied by policy: {why}"),
                None => "not run: denied by policy".into(),
            },
            (Status::Skipped, Some(Skip::Declined)) => match error {
                Some(note) => format!("not run: the user declined: {note}"),
                None => "not run: the user declined".into(),
            },
            (Status::Skipped, Some(Skip::ApprovalRequired)) => {
                "not run: it needs the user's approval".into()
            }
            (Status::Skipped, Some(Skip::Invalid)) => {
                format!("not run: {}", error.unwrap_or("invalid"))
            }
            (Status::Skipped, _) => "not run".into(),
            (Status::Edited, _) => "edited".into(),
        }
    }
}
/// The shell call's arguments; a missing `timeout` means the default.
#[derive(Debug)]
pub struct Arguments {
    pub command: Option<String>,
    pub timeout: Option<u32>,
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
const MCP_ARGUMENTS: [&str; 8] = [
    "server",
    "tool",
    "arguments",
    "from",
    "load",
    "schema",
    "timeout",
    "store",
];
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
/// What `agent` does, and what each action takes besides its `action`.
const ACTIONS: [&str; 2] = ["send", "stop"];
const ACTIONS_FIELDS: [(&str, &[&str]); 2] = [
    ("send", &["name", "profile", "prompt", "attach"]),
    ("stop", &["name"]),
];
const AGENT_ARGUMENTS: [&str; 6] = ["action", "name", "profile", "prompt", "attach", "load"];
/// A call's arguments, by its tool.
#[derive(Debug)]
pub enum Tool {
    Shell(Arguments),
    Mcp(McpArguments),
    Agent(AgentArguments),
}
/// `view` last: it is offered only to models that take files.
const ARGUMENTS: [&str; 6] = ["command", "timeout", "read", "load", "store", "view"];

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
        if message.role == Role::Tool {
            self.pending.pop_front();
        }
        for call in &message.tool_calls {
            self.ids.insert(call.id.clone());
            self.pending.push_back(call.id.clone());
        }
    }
    /// Whether `push` would take the message.
    fn value(message: &Message) -> Result<()> {
        if message.provider_state.is_some() && message.role != Role::Assistant {
            return Err(Error::new("InvalidTranscript"));
        }
        if message
            .reasoning
            .as_ref()
            .is_some_and(|s| s.len() > TEXT_LIMIT)
        {
            return Err(Error::new("ResponseLimit"));
        }
        let files = match message.role {
            Role::User | Role::Tool => crate::media::FILES_LIMIT,
            _ => 0,
        };
        let framed = match message.prompt {
            None => true,
            Some(Prompt::Checkpoint) => {
                message.role == Role::Assistant
                    && message.tool_calls.is_empty()
                    && message.reasoning.is_none()
                    && message.provider_state.is_none()
            }
            Some(Prompt::Note) => {
                message.role == Role::User && message.files.is_empty() && message.own.is_none()
            }
        };
        if (message.reasoning.is_some() && message.role != Role::Assistant)
            || !framed
            || (message.result.is_some() != (message.role == Role::Tool))
            || message.files.len() > files
            || !message.files.iter().all(Media::valid)
        {
            return Err(Error::new("InvalidTranscript"));
        }
        if message
            .tool_call_id
            .as_deref()
            .is_some_and(|id| !text::valid(id, 256))
            || (message.role == Role::Tool) != message.tool_call_id.is_some()
            || (!message.tool_calls.is_empty() && message.role != Role::Assistant)
            || (message.content.is_none()
                && message.tool_calls.is_empty()
                && message.reasoning.is_none())
        {
            return Err(Error::new("InvalidTranscript"));
        }
        Ok(())
    }
    pub fn check(&self, message: &Message) -> Result<()> {
        Self::value(message)?;
        if message.role == Role::Tool {
            let expected = (self.pending.front()).ok_or(Error::new("UnexpectedToolResult"))?;
            if message.content.is_none()
                || !message.tool_calls.is_empty()
                || message.tool_call_id.as_ref() != Some(expected)
            {
                return Err(Error::new("InvalidTranscript"));
            }
            return Ok(());
        }
        if !self.pending.is_empty()
            || message.tool_call_id.is_some()
            || (message.content.is_none()
                && message.tool_calls.is_empty()
                && message.reasoning.is_none())
        {
            return Err(Error::new("InvalidTranscript"));
        }
        if !message.tool_calls.is_empty() && message.role != Role::Assistant {
            return Err(Error::new("InvalidTranscript"));
        }
        validate_calls(&message.tool_calls)?;
        if message
            .tool_calls
            .iter()
            .any(|call| self.ids.contains(&call.id))
        {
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
    timeout: u32,
    max_timeout: u32,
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
    let mut properties = json!({
        "command":{"type":"string","description":"Shell code for one step."},
        "read":{"anyOf":[{"type":"string"},{"type":"array","items":{"type":"string"},"maxItems":crate::value::LOADS_LIMIT}],"description":read},
    });
    shared(&mut properties, None);
    properties["timeout"] = if max_timeout == 0 {
        let default = match timeout {
            0 => "no limit".into(),
            s => s.to_string(),
        };
        json!({
            "type": "integer",
            "minimum": 0,
            "description": format!("Seconds before the call is stopped (0 for no limit); default {default}."),
        })
    } else {
        json!({
            "type": "integer",
            "minimum": 1,
            "maximum": max_timeout,
            "description": format!("Seconds before the call is stopped; default {timeout}."),
        })
    };
    if let Some(first) = media.first() {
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
        properties["view"] = json!({"type":"boolean","description":view});
    }
    json!({"name":name,"description":description,"parameters":{
        "type":"object","properties":properties,"required":[],"additionalProperties":false
    }})
}
/// What a conversation is told of the tool `name`, in one line: for a
/// shell, what its commands run through; for `mcp`, its servers; for
/// `agent`, the profiles a child may run with. `before` is what the
/// conversation said of it last, when that holds no longer.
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
fn shell_how(shown: &str) -> (&'static str, String) {
    if let Some(clean) = shown.strip_suffix(" (stdin)") {
        ("on stdin of", clean.to_owned())
    } else if let Some((before, after)) = shown.rsplit_once(" (stdin) (env: ")
        && after.ends_with(')')
    {
        ("on stdin of", format!("{before} (env: {after}"))
    } else {
        ("as the last argument of", shown.to_owned())
    }
}

pub fn told(name: &str, before: Option<&str>, now: &str) -> String {
    match (name, before) {
        ("mcp", None) => format!("[`mcp` servers: {now}]"),
        ("mcp", Some(_)) => format!("[`mcp` servers from now on: {now}]"),

        ("agent", None) => format!("[`agent` profiles: {now}]"),
        ("agent", Some(_)) => format!("[`agent` profiles from now on: {now}]"),

        (_, None) => {
            let (how, shown) = shell_how(now);
            format!("[`{name}`: commands run {how} `{shown}`]")
        }
        (_, Some(before)) => {
            let (was, before) = shell_how(before);
            let (how, now) = shell_how(now);
            format!(
                "[the tool `{name}` changed: commands ran {was} `{before}` \
                 until now, and run {how} `{now}` from now on]"
            )
        }
    }
}
/// The fields every tool shares: `timeout` and `store`. `default` ends the
/// timeout's description, saying what leaving it out means, which differs by
/// tool; `None` leaves the field to the tool that states its own.
fn shared(properties: &mut Value, default: Option<&str>) {
    let store = "Store the whole output under this name for `read`; you get only its size. \
                 Not with `view`.";
    if let Some(default) = default {
        let timeout = format!("Seconds before the call is stopped{default}");
        properties["timeout"] =
            json!({"type":"integer","minimum":1,"maximum":TIMEOUT_LIMIT,"description":timeout});
    }
    properties["store"] = json!({"type":"string","maxLength":NAME_LIMIT,"description":store});
}
/// The `mcp` tool: `text`. Which servers there are is the conversation's
/// to say (`told`).
pub fn mcp_schema(text: &str, timeout: u32) -> Value {
    let description = text.trim_end();
    let mut properties = json!({
        "server":{"type":"string","description":"Server name."},
        "tool":{"type":"string","description":"Tool to call; with `server` alone, its tools are listed."},
        "arguments":{"type":"object","description":"The tool's own arguments; leave it out for none."},
        "from":{"type":"string","description":"The arguments as one stored value or mount's file instead of `arguments`, as `notes/args.json`."},
        "schema":{"type":"boolean","description":"true: return the tool's arguments schema instead of calling it."},
    });
    shared(
        &mut properties,
        Some(&format!(
            ", restarting the server; default: the server's, else {timeout}."
        )),
    );
    json!({"name":"mcp","description":description,"parameters":{
        "type":"object","properties":properties,"required":["server"],"additionalProperties":false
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
    let properties = json!({
        "action":{"type":"string","enum":["send","stop"],"description":action},
        "name":{"type":"string","maxLength":64,"description":"For send and stop: the child. A new name starts one."},
        "profile":{"type":"string","description":"For send: a profile this session may start; needed for a new name."},
        "prompt":{"type":"string","description":"For send: the message, complete enough to need no questions."},
        "attach":{"type":"string","description":format!("For send: {attach}")},
    });

    json!({"name":"agent","description":description,"parameters":{
        "type":"object","properties":properties,"required":["action"],"additionalProperties":false
    }})
}
/// Whether `messages` call `tool`: then it stays declared, as providers may
/// refuse calls to a tool they were not offered.
pub fn used(messages: &[Message], tool: &str) -> bool {
    let calls = messages.iter().flat_map(|m| &m.tool_calls);
    calls.into_iter().any(|call| call.function.name == tool)
}
