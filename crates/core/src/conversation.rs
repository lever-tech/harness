//! The conversation: messages, the shell calls in them, and their results, in
//! an order the transcript checks.
use crate::{
    error::{Error, Result},
    json,
    media::{self, Kind, Media},
    text,
    wire::Wire,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashSet, VecDeque};

/// Calls a reply may hold; a reply with more is not answered.
pub const CALL_LIMIT: usize = 16;
pub const ARGUMENT_LIMIT: usize = 64 * 1024;
/// Bytes of one command: room for a whole file in a heredoc.
pub const COMMAND_LIMIT: usize = 60 * 1024;
/// The longest time limit a call may ask for, in seconds.
pub const TIMEOUT_LIMIT: u32 = 1800;
/// Bytes of the reason an `invalid` result gives.
pub const REASON_LIMIT: usize = 1024;
pub const TEXT_LIMIT: usize = 1024 * 1024;
/// Bytes of one prompt: a user message, or the instructions.
pub const PROMPT_LIMIT: usize = 256 * 1024;
/// Bytes of output a tool call may write.
pub const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Function {
    pub name: String,
    pub arguments: String,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub id: String,
    /// Always `function`; the chat wire's `type`.
    #[serde(rename = "type", default)]
    pub kind: CallKind,
    pub function: Function,
}
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CallKind {
    #[default]
    Function,
}
impl Call {
    pub fn shell(id: String, arguments: String) -> Self {
        Self {
            id,
            kind: CallKind::Function,
            function: Function {
                name: "shell".into(),
                arguments,
            },
        }
    }
    /// A call any provider takes back: an ID, a plain name, and arguments
    /// that are a JSON object (`repair` makes them so). It may still be
    /// unable to run; `arguments` says why.
    pub fn validate(&self) -> Result<()> {
        let Function { name, arguments } = &self.function;
        let plain = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
        if !text::valid(&self.id, 256)
            || !text::valid(name, 128)
            || !name.chars().all(plain)
            || object(arguments, false).is_err()
        {
            return Err(Error::new("InvalidToolCall"));
        }
        Ok(())
    }
    /// The arguments of a call to one of the tools offered, or why it
    /// cannot run, in words for the model. `view` is a shell argument only
    /// where the model was offered it; `mcp` and `agent` say whether those
    /// tools were offered.
    pub fn tool(&self, view: bool, mcp: bool, agent: bool) -> std::result::Result<Tool, String> {
        match self.function.name.as_str() {
            "mcp" if mcp => self.mcp().map(Tool::Mcp),
            "agent" if agent => self.agent().map(Tool::Agent),
            "shell" => self.arguments(view).map(Tool::Shell),
            name => {
                let offered = [("mcp", mcp), ("agent", agent)];
                let others: Vec<_> = (offered.iter())
                    .filter(|(_, o)| *o)
                    .map(|(n, _)| *n)
                    .collect();
                Err(match others.as_slice() {
                    [] => format!("unknown tool {name:?}; the only tool is shell"),
                    [other] => format!("unknown tool {name:?}; the tools are shell and {other}"),
                    _ => format!("unknown tool {name:?}; the tools are shell, mcp and agent"),
                })
            }
        }
    }
    /// The shell arguments, or why the call cannot run, in words for the
    /// model. `view` is an argument only where the model was offered it.
    pub fn arguments(&self, view: bool) -> std::result::Result<Arguments, String> {
        let name = &self.function.name;
        if name != "shell" {
            return Err(format!("unknown tool {name:?}; the only tool is shell"));
        }
        let mut fields = self.fields(&ARGUMENTS[..ARGUMENTS.len() - usize::from(!view)])?;
        // Null is the same as leaving an argument out.
        let mut take = |name| fields.remove(name).filter(|value| !value.is_null());
        let command = match take("command") {
            Some(Value::String(command)) if text::valid(&command, COMMAND_LIMIT) => Some(command),
            Some(Value::String(_)) => {
                return Err(format!(
                    "command must be 1 to {COMMAND_LIMIT} bytes, without NUL"
                ));
            }
            None => None,
            Some(other) => {
                return Err(format!(
                    "command must be one string of shell code, such as \"ls -la\", not {}",
                    kind(&other)
                ));
            }
        };
        let timeout = timeout(take("timeout"))?;
        let load = load(take("load"))?;
        if command.is_none() && load.is_none() {
            return Err("give command or load".into());
        }
        if command.is_none() && timeout.is_some() {
            return Err("timeout needs command".into());
        }
        let store = store(take("store"))?;
        let view = match take("view") {
            None => false,
            Some(Value::Bool(view)) => view,
            Some(_) => return Err("view must be true or false".into()),
        };
        if view && store.is_some() {
            return Err("store and view do not go together: view's stdout is a file".into());
        }
        Ok(Arguments {
            command,
            timeout,
            load,
            store,
            view,
        })
    }
    /// The `mcp` arguments, or why the call cannot run.
    fn mcp(&self) -> std::result::Result<McpArguments, String> {
        let mut fields = self.fields(&MCP_ARGUMENTS)?;
        let mut take = |name| fields.remove(name).filter(|value| !value.is_null());
        let server = match take("server") {
            Some(Value::String(server)) if server_named(&server) => server,
            None => return Err("server is missing: give the name of an MCP server".into()),
            Some(other) => {
                return Err(format!(
                    "server must be a server's name, not {}",
                    text::prefix(&other.to_string(), 80)
                ));
            }
        };
        let tool = match take("tool") {
            None => None,
            Some(Value::String(tool)) if tool_named(&tool) => Some(tool),
            Some(other) => {
                return Err(format!(
                    "tool must be a tool's name, not {}",
                    text::prefix(&other.to_string(), 80)
                ));
            }
        };
        let arguments = match take("arguments") {
            None => None,
            Some(Value::Object(arguments)) => Some(arguments),
            Some(other) => {
                return Err(format!(
                    "arguments must be an object, {{}} for none, not {}",
                    kind(&other)
                ));
            }
        };
        if arguments.is_some() && tool.is_none() {
            return Err("arguments need a tool to call: give tool too".into());
        }
        let load = load(take("load"))?;
        if load.is_some() && arguments.is_some() {
            return Err("load and arguments do not go together: load holds the arguments".into());
        }
        if load.is_some() && tool.is_none() {
            return Err("load needs a tool to call: give tool too".into());
        }
        Ok(McpArguments {
            server,
            tool,
            arguments,
            load,
            timeout: timeout(take("timeout"))?,
            store: store(take("store"))?,
        })
    }
    /// The `agent` arguments, or why the call cannot run: `wait` waits,
    /// `stop` stops, else it sends `prompt` to the child `name`.
    fn agent(&self) -> std::result::Result<AgentArguments, String> {
        let mut fields = self.fields(&AGENT_ARGUMENTS)?;
        let mut take = |name| fields.remove(name).filter(|value| !value.is_null());
        let (wait, stop, timeout) = (take("wait"), take("stop"), take("timeout"));
        let (name, profile, prompt, load) =
            (take("name"), take("profile"), take("prompt"), take("load"));
        let store = store(take("store"))?;
        let child = |name: Option<Value>| match name {
            Some(Value::String(name)) if child_named(&name) => Ok(name),
            None => Err("name is missing: give the child's name".to_string()),
            Some(other) => Err(format!(
                "name must be 1 to 64 of A-Z a-z 0-9 _ -, not {}",
                text::prefix(&other.to_string(), 80)
            )),
        };
        let alone = |field: &str, others: &[(&str, &Option<Value>)]| match others
            .iter()
            .find(|(_, value)| value.is_some())
        {
            Some((other, _)) => Err(format!("{field} and {other} do not go together")),
            None => Ok(()),
        };
        let action = if let Some(wait) = wait {
            alone(
                "wait",
                &[
                    ("name", &name),
                    ("profile", &profile),
                    ("prompt", &prompt),
                    ("load", &load),
                    ("stop", &stop),
                ],
            )?;
            let names = match wait {
                Value::Array(names) => names,
                other => {
                    return Err(format!(
                        "wait must be an array of children's names, [] for all, not {}",
                        kind(&other)
                    ));
                }
            };
            let names = (names.into_iter())
                .map(|name| child(Some(name)))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let timeout = match timeout {
                None => None,
                Some(value) => match value.as_f64().filter(|s| s.fract() == 0.0) {
                    Some(s) if (0.0..=TIMEOUT_LIMIT.into()).contains(&s) => Some(s as u32),
                    _ => {
                        return Err(format!(
                            "timeout must be a whole number from 0 to {TIMEOUT_LIMIT}, not {}",
                            text::prefix(&value.to_string(), 64)
                        ));
                    }
                },
            };
            AgentAction::Wait { names, timeout }
        } else if let Some(stop) = stop {
            alone(
                "stop",
                &[
                    ("profile", &profile),
                    ("prompt", &prompt),
                    ("load", &load),
                    ("timeout", &timeout),
                ],
            )?;
            if stop != Value::Bool(true) {
                return Err("stop must be true".into());
            }
            AgentAction::Stop { name: child(name)? }
        } else {
            alone("prompt", &[("timeout", &timeout)])?;
            let name = child(name)?;
            let profile = match profile {
                None => None,
                Some(Value::String(profile)) if text::valid_label(&profile) => Some(profile),
                Some(other) => {
                    return Err(format!(
                        "profile must be a profile's name, not {}",
                        text::prefix(&other.to_string(), 80)
                    ));
                }
            };
            let prompt = match prompt {
                Some(Value::String(prompt)) if text::valid(&prompt, PROMPT_LIMIT) => prompt,
                Some(Value::String(_)) => {
                    return Err(format!(
                        "prompt must be 1 to {} KiB, without NUL",
                        PROMPT_LIMIT / 1024
                    ));
                }
                None => {
                    return Err("prompt is missing: give the message to the child, \
                                or wait or stop"
                        .into());
                }
                Some(other) => {
                    return Err(format!("prompt must be a string, not {}", kind(&other)));
                }
            };
            AgentAction::Send {
                name,
                profile,
                prompt,
                load: self::load(load)?,
            }
        };
        if store.is_some()
            && !matches!(&action, AgentAction::Wait { names, .. } if names.len() == 1)
        {
            return Err(
                r#"store needs a wait on one child: {"wait": ["NAME"], "store": "…"}"#.into(),
            );
        }
        Ok(AgentArguments { action, store })
    }
    fn fields(&self, known: &[&str]) -> std::result::Result<Map<String, Value>, String> {
        let value = json::strict(self.function.arguments.as_bytes())
            .map_err(|e| format!("invalid arguments: {e}"))?;
        let Value::Object(mut fields) = value else {
            return Err("the arguments must be a JSON object".into());
        };
        // The one-sentence caption a session's recorded tool schema may still
        // require: taken, never shown, so the call it rides on runs.
        fields.remove("description");
        if let Some(name) = fields.keys().find(|name| !known.contains(&name.as_str())) {
            let name = text::prefix(name, 64);
            return Err(format!(
                "unknown argument {name:?}; the arguments are {known:?}"
            ));
        }
        Ok(fields)
    }
    /// The name a call stores its output under, when its arguments hold a
    /// valid one, whatever else is wrong with them: a call that cannot run
    /// still leaves the name referring to nothing.
    pub fn store(&self) -> Option<String> {
        let value = json::strict(self.function.arguments.as_bytes()).ok()?;
        let name = value.get("store")?.as_str()?;
        store_named(name).then(|| name.into())
    }
}
/// A name `store` may bind: a plain name that is not a number.
pub fn store_named(name: &str) -> bool {
    named(name) && !number(name)
}
/// The longest name of a stored output.
pub const NAME_LIMIT: usize = 64;
/// The longest `MOUNT/PATH` that `load` takes.
pub const PATH_LIMIT: usize = 1024;
/// A stored output's name or number: 1 to `NAME_LIMIT` of A-Z a-z 0-9 _ . -.
fn named(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    (1..=NAME_LIMIT).contains(&name.len()) && name.bytes().all(plain)
}
/// The mount and the path under it that `name` reads, when it is
/// `MOUNT/PATH`: a mount's name, then plain names, none `.` or `..`, so the
/// path never leaves the mount by its spelling.
pub fn mounted(name: &str) -> Option<(&str, &str)> {
    let (mount, path) = name.split_once('/')?;
    let plain = |part: &str| !part.is_empty() && part != "." && part != "..";
    (server_named(mount)
        && text::valid(name, PATH_LIMIT)
        && !name.chars().any(text::moves)
        && path.split('/').all(plain))
    .then_some((mount, path))
}
/// Only digits: the number of an output, never a name a call gives.
pub fn number(name: &str) -> bool {
    name.bytes().all(|b| b.is_ascii_digit())
}
fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "true or false",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}
fn timeout(value: Option<Value>) -> std::result::Result<Option<u32>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let s = (value.as_f64()).filter(|s| s.fract() == 0.0);
    match s.filter(|s| (1.0..=TIMEOUT_LIMIT.into()).contains(s)) {
        Some(s) => Ok(Some(s as u32)),
        None => Err(format!(
            "timeout must be a whole number from 1 to {TIMEOUT_LIMIT}, not {}",
            text::prefix(&value.to_string(), 64)
        )),
    }
}
fn store(value: Option<Value>) -> std::result::Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(Value::String(name)) if named(&name) && !number(&name) => Ok(Some(name)),
        Some(Value::String(name)) if named(&name) => Err(format!(
            "store must not be only digits: numbers already name outputs, not {name:?}"
        )),
        Some(other) => Err(format!(
            "store must be 1 to {NAME_LIMIT} of A-Z a-z 0-9 _ . -, not {}",
            text::prefix(&other.to_string(), 80)
        )),
    }
}
fn load(value: Option<Value>) -> std::result::Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(Value::String(name)) if named(&name) || mounted(&name).is_some() => Ok(Some(name)),
        Some(other) => Err(format!(
            "load must be a stored output's name or number, an attachment's name, \
             or MOUNT/PATH, not {}",
            text::prefix(&other.to_string(), 80)
        )),
    }
}
/// A child's name: 1 to 64 of A-Z a-z 0-9 _ -, a directory's name.
pub fn child_named(name: &str) -> bool {
    server_named(name)
}
/// An MCP server's name in the config: 1 to 64 of A-Z a-z 0-9 _ -.
pub fn server_named(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_-".contains(&b);
    (1..=64).contains(&name.len()) && name.bytes().all(plain)
}
/// A name an MCP tool may have: 1 to 128 of A-Z a-z 0-9 _ . -.
pub fn tool_named(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    (1..=128).contains(&name.len()) && name.bytes().all(plain)
}
/// Arguments a provider would not take back become `{}`: a provider that
/// parses them would reject every later request. Returns why, with the start
/// of what the model sent. `long` says the stream sent more than was kept.
pub fn repair(arguments: &mut String, long: bool) -> Option<String> {
    let why = object(arguments, long).err()?;
    let shown = text::prefix(arguments, 256);
    let verb = if shown.len() == arguments.len() {
        "were"
    } else {
        "began"
    };
    let reason = format!(
        "the arguments {why}, so they were replaced with {{}}. They {verb}: {}",
        Value::from(shown)
    );
    *arguments = "{}".into();
    Some(reason)
}
/// Why arguments are not a JSON object within `ARGUMENT_LIMIT`.
fn object(arguments: &str, long: bool) -> std::result::Result<(), String> {
    if long || arguments.len() > ARGUMENT_LIMIT {
        return Err(format!("passed {} KiB", ARGUMENT_LIMIT / 1024));
    }
    match json::strict(arguments.as_bytes()) {
        Ok(value) if value.is_object() => Ok(()),
        Ok(_) => Err("are not a JSON object".into()),
        Err(error) => Err(format!("are not valid JSON ({error})")),
    }
}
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
    /// checks signed thinking against it (`wire::Prefix`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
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
    /// `reasoning_details`. It goes back only while it still says what the
    /// message does (see `Wire::request`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_state: Option<Replay>,
    /// Tool messages only: what happened to the call. Never sent; the model
    /// reads `content`, which says the same in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResult>,
    /// Harness framing, never user authority. Compaction checkpoints are
    /// assistant messages; their continuation framing is added only on wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
    /// Tool and user messages only: files the model looks at, stored in the
    /// session directory. A tool message has at most one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Media>,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Prompt {
    /// A summary-only checkpoint, framed for continuation on the wire.
    Checkpoint,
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
        }
    }
    pub fn typed(&self) -> bool {
        self.role == Role::User && self.prompt.is_none()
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
    /// Bytes of output, all kept in `artifact`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub output_bytes: usize,
    /// Wall-clock milliseconds the call took, when it ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// The cause of `limit` or `failed`, or why an `invalid` call cannot run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When the call began, on the wall clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<u64>,
    /// The call's primary value, when it produced one (`docs/contract.md`).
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
            artifact: None,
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
            (Status::Skipped, Some(Skip::Declined)) => "not run: the user declined".into(),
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
    /// What stdin reads whole: a stored output, an attachment, or a mounted
    /// file.
    pub load: Option<String>,
    /// The name the whole output is stored under, instead of being read.
    pub store: Option<String>,
    /// Stdout is a file to look at.
    pub view: bool,
}
/// The `mcp` call's arguments: `server` alone lists its tools, with `tool`
/// it describes one, and with `arguments`, or `load` holding them, it calls
/// it.
#[derive(Debug)]
pub struct McpArguments {
    pub server: String,
    pub tool: Option<String>,
    pub arguments: Option<Map<String, Value>>,
    pub load: Option<String>,
    pub timeout: Option<u32>,
    pub store: Option<String>,
}
/// An `mcp` call in one line, for people: its server, its tool, and its
/// arguments as JSON, or what holds them.
pub fn mcp_text(args: &McpArguments) -> String {
    mcp_line(
        &args.server,
        args.tool.as_deref(),
        args.arguments.as_ref(),
        args.load.as_deref(),
    )
}
/// `SERVER TOOL ARGUMENTS`, or `SERVER TOOL < "NAME"` when `load` holds the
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
const MCP_ARGUMENTS: [&str; 6] = ["server", "tool", "arguments", "load", "timeout", "store"];
/// The `agent` call's arguments: what it does, and as other calls, the name
/// its result is stored under.
#[derive(Clone, Debug)]
pub struct AgentArguments {
    pub action: AgentAction,
    pub store: Option<String>,
}
#[derive(Clone, Debug, PartialEq)]
pub enum AgentAction {
    /// Start the child `name` with `profile`, or send it the next message.
    /// `load` is added to the prompt.
    Send {
        name: String,
        profile: Option<String>,
        prompt: String,
        load: Option<String>,
    },
    /// Wait until these children are idle, all of them when none are named,
    /// for at most `timeout`; 0 reads how they stand.
    Wait {
        names: Vec<String>,
        timeout: Option<u32>,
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
        AgentAction::Wait { names, .. } if names.is_empty() => "wait for all".into(),
        AgentAction::Wait { names, .. } => format!("wait for {}", names.join(", ")),
        AgentAction::Stop { name } => format!("stop {name}"),
    }
}
const AGENT_ARGUMENTS: [&str; 8] = [
    "name", "profile", "prompt", "load", "wait", "timeout", "stop", "store",
];
/// A call's arguments, by its tool.
#[derive(Debug)]
pub enum Tool {
    Shell(Arguments),
    Mcp(McpArguments),
    Agent(AgentArguments),
}
/// `view` last: it is offered only to models that take files.
const ARGUMENTS: [&str; 5] = ["command", "timeout", "load", "store", "view"];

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
    pub fn new<'a>(messages: impl IntoIterator<Item = &'a Message>) -> Result<Self> {
        let mut transcript = Self::default();
        for message in messages {
            transcript.push(message)?;
        }
        Ok(transcript)
    }
    /// Authored context retains IDs and values, but does not schedule calls.
    /// Provider-specific sequencing is checked at projection, not by an edit.
    pub fn authored<'a>(messages: impl IntoIterator<Item = &'a Message>) -> Result<Self> {
        let mut transcript = Self::default();
        for message in messages {
            if message
                .content
                .as_ref()
                .is_some_and(|s| s.len() > TEXT_LIMIT)
                || message.tool_calls.len() > CALL_LIMIT
                || (message.role == Role::User
                    && message.content.as_ref().is_none_or(|s| {
                        s.len() > PROMPT_LIMIT || (s.is_empty() && message.files.is_empty())
                    }))
            {
                return Err(Error::new("InvalidRecord"));
            }
            Self::value(message)?;
            for call in &message.tool_calls {
                call.validate()?;
                transcript.ids.insert(call.id.clone());
            }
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
    pub fn push(&mut self, message: &Message) -> Result<()> {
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
            Role::User => usize::MAX,
            Role::Tool => 1,
            _ => 0,
        };
        if (message.reasoning.is_some() && message.role != Role::Assistant)
            || (message.prompt.is_some()
                && (message.role != Role::Assistant
                    || !message.tool_calls.is_empty()
                    || message.reasoning.is_some()
                    || message.provider_state.is_some()))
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
            || (message.content.is_none() && message.tool_calls.is_empty())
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
            || (message.content.is_none() && message.tool_calls.is_empty())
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
/// The shell tool: `text`, then `mounted`, what `load` reads under the
/// mounts, then what the user sees of each call and how many calls run in
/// one reply.
/// `timeout` is the default time limit, in seconds, that a call's own
/// `timeout` overrides. `view` is offered only with `media`, the types the
/// model takes, and names only those.
pub fn shell_schema(text: &str, timeout: u32, media: &[Kind], mounted: &str) -> Value {
    let seen = format!(
        "The user sees each command and how it ended, not its output. \
         At most {CALL_LIMIT} calls per reply."
    );
    let description = match mounted.trim_end() {
        "" => format!("{} {seen}", text.trim_end()),
        mounted => format!("{}\n\n{mounted}\n\n{seen}", text.trim_end()),
    };

    let load = "A stored output's name or number, an attachment's name, or MOUNT/PATH. \
                With command: stdin; without command: return its content. \
                An earlier call in the reply may store it.";
    let mut properties = json!({
        "command":{"type":"string","description":"Shell code for one step."},
        "load":{"type":"string","description":load},
    });
    shared(&mut properties, Some(&format!("; default {timeout}.")));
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
    json!({"name":"shell","description":description,"parameters":{
        "type":"object","properties":properties,"required":[],"additionalProperties":false
    }})
}
/// The tools a request carries, with the shell tool's description naming
/// the shell its commands run through: the session's, which a frame never
/// holds, so the model knows where it works and `/shell` reaches it.
pub fn placed(tools: &[Value], shell: &crate::argv::Argv) -> Vec<Value> {
    let mut tools = tools.to_vec();
    for tool in &mut tools {
        if tool["name"] == "shell"
            && let Some(Value::String(text)) = tool.get_mut("description")
        {
            *text += &format!(" Commands run as the last argument of `{}`.", shell.line());
        }
    }
    tools
}
/// The fields every tool shares: `timeout` and `store`. `default` ends the
/// timeout's description, saying what leaving it out means, which differs by
/// tool; `None` leaves the field to the tool that states its own.
fn shared(properties: &mut Value, default: Option<&str>) {
    let store = "Store the whole output under this name for `load`; you get only its size.";
    if let Some(default) = default {
        let timeout = format!("Seconds before the call is stopped{default}");
        properties["timeout"] =
            json!({"type":"integer","minimum":1,"maximum":TIMEOUT_LIMIT,"description":timeout});
    }
    properties["store"] = json!({"type":"string","maxLength":NAME_LIMIT,"description":store});
}
/// The `mcp` tool: `text`, then the MCP `servers` the profile names; with
/// none, it says so, for a conversation that already called it.
pub fn mcp_schema(text: &str, servers: &[&str], timeout: u32) -> Value {
    let servers = match servers {
        [] => "No servers available.".into(),
        servers => format!("Servers: {}.", servers.join(", ")),
    };
    let description = format!("{} {servers}", text.trim_end());
    let mut properties = json!({
        "server":{"type":"string","description":"Server name."},
        "tool":{"type":"string","description":"Tool name."},
        "arguments":{"type":"object","description":"Tool arguments; {} for none."},
        "load":{"type":"string","description":"`arguments` from a stored output or MOUNT/PATH."},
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
/// The `agent` tool: `text`, then the `profiles` a child may run with and
/// how many children of this session may run at once, `cap`.
pub fn agent_schema(text: &str, profiles: &[String], cap: u32) -> Value {
    let profiles = match profiles {
        [] => "No profiles available.".into(),
        profiles => format!(
            "Profiles: {}. At most {cap} run at once.",
            profiles.join(", ")
        ),
    };
    let description = format!("{} {profiles}", text.trim_end());
    let mut properties = json!({
        "name":{"type":"string","maxLength":64,"description":"Child name: a new one starts a child, a known one gets the message."},
        "profile":{"type":"string","description":"Profile for a new child."},
        "prompt":{"type":"string","description":"Message to the child, complete enough to need no questions."},
        "load":{"type":"string","description":"Appended to the prompt; as shell's `load`."},
        "wait":{"type":"array","items":{"type":"string"},"description":"Children to wait for, [] for all."},
        "stop":{"type":"boolean","description":"Stop the child's current turn."},
    });
    shared(&mut properties, None);
    properties["timeout"] = json!({"type":"integer","minimum":0,"maximum":TIMEOUT_LIMIT,"description":"With `wait`: max seconds; 0 only reports status. Default: until idle."});

    json!({"name":"agent","description":description,"parameters":{
        "type":"object","properties":properties,"required":[],"additionalProperties":false
    }})
}
/// Whether `messages` call `tool`: then it stays declared, as providers may
/// refuse calls to a tool they were not offered.
pub fn used(messages: &[Message], tool: &str) -> bool {
    let calls = messages.iter().flat_map(|m| &m.tool_calls);
    calls.into_iter().any(|call| call.function.name == tool)
}

/// The file that keeps the full output of tool call `index`.
pub fn artifact(index: usize) -> String {
    format!("tool-{index}.bin")
}
pub fn artifact_index(name: &str) -> Option<usize> {
    let digits = name.strip_prefix("tool-")?.strip_suffix(".bin")?;
    let index: usize = digits.parse().ok()?;
    (index < usize::MAX && digits == index.to_string()).then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    // The prompts live beside the config that names them; the schema and
    // the text it documents are checked together.
    const SHELL: &str = include_str!("../../config/src/prompts/shell.md");
    const MCP: &str = include_str!("../../config/src/prompts/mcp.md");
    /// `arguments => error` lines.
    fn cases(table: &str) -> impl Iterator<Item = (&str, &str)> {
        table
            .trim()
            .lines()
            .map(|line| line.trim().split_once(" => ").unwrap())
    }
    fn call(name: &str, arguments: &str) -> Call {
        let mut call = Call::shell("c".into(), arguments.into());
        call.function.name = name.into();
        call
    }
    fn args(arguments: &str, view: bool) -> std::result::Result<Arguments, String> {
        call("shell", arguments).arguments(view)
    }
    #[test]
    fn the_arguments_are_the_command_and_an_optional_timeout() {
        let args = |arguments: &str| args(arguments, false).map(|a| (a.command, a.timeout));
        let ls = |timeout| Ok((Some("ls".into()), timeout));
        assert_eq!(args(r#"{"command":"ls","timeout":null}"#), ls(None));
        assert_eq!(args(r#"{"command":"ls","timeout":30.0}"#), ls(Some(30)));
        let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT));
        assert!(args(&long).is_ok());
        for (arguments, error) in cases(
            r#"
            {} => give command or load
            {"cwd":"."} => unknown argument "cwd"; the arguments are ["command", "timeout", "load", "store"]
            {"command":["ls","-la"]} => command must be one string of shell code, such as "ls -la", not an array
            {"command":""} => command must be 1 to 61440 bytes, without NUL
            {"command":"ls","timeout":"60s"} => timeout must be a whole number from 1 to 1800, not "60s"
            {"command":"ls","timeout":0} => timeout must be a whole number from 1 to 1800, not 0
            {"command":"ls","timeout":1801} => timeout must be a whole number from 1 to 1800, not 1801
            {"command":"ls","dir":"."} => unknown argument "dir"; the arguments are ["command", "timeout", "load", "store"]
            "#,
        ) {
            assert_eq!(args(arguments).unwrap_err(), error, "{arguments}");
        }
        let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT + 1));
        assert!(args(&long).is_err());
        // A caption a recorded schema asks for is taken, and never offered.
        let caption = args(r#"{"command":"ls","description":"list"}"#).unwrap();
        assert_eq!(caption.0.as_deref(), Some("ls"));
        let schema = shell_schema(SHELL, 60, &[], "");
        let parameters = &schema["parameters"];
        assert_eq!(parameters["required"], json!([]));
        assert!(parameters["properties"].get("description").is_none());
        let text = schema["description"].as_str().unwrap();
        assert!(!text.contains("description"), "{text}");
    }
    #[test]
    fn a_direct_read_needs_load_and_refuses_a_process_timeout() {
        let direct = args(r#"{"load":"skills/read.md"}"#, false).unwrap();
        assert!(direct.command.is_none());
        assert_eq!(direct.load.as_deref(), Some("skills/read.md"));
        assert!(args(r#"{"command":null,"load":"0","timeout":null}"#, false).is_ok());
        assert_eq!(args(r#"{}"#, false).unwrap_err(), "give command or load");
        assert_eq!(
            args(r#"{"load":"0","timeout":1}"#, false).unwrap_err(),
            "timeout needs command"
        );
        assert_eq!(
            args(r#"{"load":"0","command":""}"#, false).unwrap_err(),
            "command must be 1 to 61440 bytes, without NUL"
        );
        assert!(
            args(r#"{"load":"photo.png","view":true}"#, true)
                .unwrap()
                .view
        );
    }

    #[test]
    fn store_is_a_name_and_load_a_name_number_or_mounted_path() {
        let call = |arguments: &str| call("shell", arguments);
        let args = |arguments: &str| args(arguments, true).map(|a| (a.load, a.store));
        let long = "n".repeat(NAME_LIMIT);
        let named = format!(r#"{{"command":"wc","load":"3","store":"{long}"}}"#);
        assert_eq!(args(&named), Ok((Some("3".into()), Some(long.clone()))));
        assert_eq!(call(&named).store(), Some(long));
        let unnamed = args(r#"{"command":"wc","load":"a-1.b_C","store":null}"#);
        assert_eq!(unnamed, Ok((Some("a-1.b_C".into()), None)));
        let skill = args(r#"{"command":"cat","load":"skills/x/SKILL.md"}"#);
        assert_eq!(skill, Ok((Some("skills/x/SKILL.md".into()), None)));

        let bad = |name: &str| {
            format!(
                "load must be a stored output's name or number, an attachment's name, \
                 or MOUNT/PATH, not {name}"
            )
        };
        for (arguments, error) in cases(
            r#"
            {"command":"ls","store":"12"} => store must not be only digits: numbers already name outputs, not "12"
            {"command":"ls","store":"a b"} => store must be 1 to 64 of A-Z a-z 0-9 _ . -, not "a b"
            {"command":"ls","store":""} => store must be 1 to 64 of A-Z a-z 0-9 _ . -, not ""
            {"command":"cat a.png","view":true,"store":"a"} => store and view do not go together: view's stdout is a file
            "#,
        ) {
            assert_eq!(args(arguments).unwrap_err(), error, "{arguments}");
        }
        // A path never leaves its mount by its spelling.
        for name in [
            "../x", "s/../x", "s/./x", "s//x", "s/x/", "/x", "a b/x", "s/x\n",
        ] {
            let arguments = json!({"command": "ls", "load": name}).to_string();
            assert_eq!(
                args(&arguments),
                Err(bad(&json!(name).to_string())),
                "{name}"
            );
        }
        assert_eq!(args(r#"{"command":"ls","load":3}"#), Err(bad("3")));
        let deep = format!("s/{}", "a".repeat(PATH_LIMIT - 1));
        assert!(mounted(&deep).is_none() && mounted(&deep[..PATH_LIMIT]).is_some());

        assert_eq!(mounted("s/a/b.md"), Some(("s", "a/b.md")));
        let long = "n".repeat(NAME_LIMIT + 1);
        let long = format!(r#"{{"command":"ls","store":"{long}"}}"#);
        assert!(args(&long).is_err() && call(&long).store().is_none());
        // A name is a name even when the rest is wrong; a number never is.
        assert_eq!(call(r#"{"store":"a"}"#).store(), Some("a".into()));
        assert_eq!(call(r#"{"command":"ls","store":"7"}"#).store(), None);
        assert!(args(r#"{"command":"cat a.png","view":true,"load":"a"}"#).is_ok());
    }
    #[test]
    fn view_is_an_argument_only_where_it_was_offered() {
        let viewed = |arguments: &str| args(arguments, true).map(|a| a.view);
        assert_eq!(viewed(r#"{"command":"cat a.png","view":true}"#), Ok(true));
        assert_eq!(viewed(r#"{"command":"ls","view":false}"#), Ok(false));
        assert_eq!(viewed(r#"{"command":"ls","view":null}"#), Ok(false));
        for (arguments, view, error) in [
            (
                r#"{"command":"ls","view":"true"}"#,
                true,
                "view must be true or false",
            ),
            (
                r#"{"command":"ls","cwd":"."}"#,
                true,
                r#"unknown argument "cwd"; the arguments are ["command", "timeout", "load", "store", "view"]"#,
            ),
            (
                r#"{"command":"cat a.png","view":true}"#,
                false,
                r#"unknown argument "view"; the arguments are ["command", "timeout", "load", "store"]"#,
            ),
        ] {
            assert_eq!(args(arguments, view).unwrap_err(), error, "{arguments}");
        }
        let view = |kinds| {
            shell_schema(SHELL, 60, kinds, "")["parameters"]["properties"]["view"].to_string()
        };
        let jpeg = view(&[Kind::Jpeg, Kind::Webp]);
        assert!(
            jpeg.contains("stdout is one JPEG or WebP file for you to see, e.g. `cat chart.jpg`")
        );
        assert!(jpeg.contains("`magick photo.heic jpg:-`"));
        assert!(jpeg.contains("pixels") && !jpeg.contains("PDF"));
        let pdf = view(&[Kind::Pdf, Kind::Png]);
        assert!(pdf.contains("stdout is one PDF or PNG file for you to see, e.g. `cat chart.png`"));
        assert!(pdf.contains("pages") && pdf.contains("pixels"));
        let text = shell_schema(SHELL, 60, &[], "").to_string();
        assert!(!text.contains("view") && !text.contains("PNG"), "{text}");
    }
    #[test]
    fn an_agent_call_sends_waits_or_stops() {
        let agent = |arguments: &str| match call("agent", arguments).tool(false, false, true) {
            Ok(Tool::Agent(args)) => Ok((args.action.clone(), agent_text(&args.action))),
            Ok(_) => panic!("not agent"),
            Err(why) => Err(why),
        };
        for arguments in [
            r#"{"name":"a","prompt":"work","store":"answer"}"#,
            r#"{"name":"a","stop":true,"store":"answer"}"#,
            r#"{"wait":[],"store":"answer"}"#,
            r#"{"wait":["a","b"],"store":"answer"}"#,
        ] {
            assert_eq!(
                agent(arguments).unwrap_err(),
                r#"store needs a wait on one child: {"wait": ["NAME"], "store": "…"}"#
            );
        }
        assert!(agent(r#"{"wait":["a"],"store":"answer"}"#).is_ok());
        let send = agent(r#"{"name":"rev-1","profile":"cheap","prompt":"look","load":"3"}"#);
        let action = AgentAction::Send {
            name: "rev-1".into(),
            profile: Some("cheap".into()),
            prompt: "look".into(),
            load: Some("3".into()),
        };
        assert_eq!(send.unwrap(), (action, "rev-1 (cheap): look".into()));
        let wait = agent(r#"{"wait":["a","b"],"timeout":0}"#).unwrap();
        let names = vec!["a".into(), "b".into()];
        let action = AgentAction::Wait {
            names,
            timeout: Some(0),
        };
        assert_eq!(wait, (action, "wait for a, b".into()));
        assert_eq!(agent(r#"{"wait":[]}"#).unwrap().1, "wait for all");
        let stop = agent(r#"{"name":"a","stop":true}"#).unwrap().0;
        assert_eq!(stop, AgentAction::Stop { name: "a".into() });
        for (arguments, why) in cases(
            r#"
            {} => name is missing: give the child's name
            {"name":"a"} => prompt is missing: give the message to the child, or wait or stop
            {"name":"a/b","prompt":"x"} => name must be 1 to 64 of A-Z a-z 0-9 _ -, not "a/b"
            {"wait":["a"],"prompt":"x"} => wait and prompt do not go together
            {"wait":"a"} => wait must be an array of children's names, [] for all, not a string
            {"wait":[],"timeout":1801} => timeout must be a whole number from 0 to 1800, not 1801
            {"name":"a","stop":false} => stop must be true
            {"name":"a","prompt":"x","timeout":5} => prompt and timeout do not go together
            {"name":"a","prompt":""} => prompt must be 1 to 256 KiB, without NUL
            "#,
        ) {
            assert_eq!(
                agent(arguments).map(|a| a.0),
                Err(why.into()),
                "{arguments}"
            );
        }
        let schema = agent_schema("Start.", &["cheap".into(), "strong".into()], 4);
        let text = "Start. Profiles: cheap, strong. At most 4 run at once.";
        assert_eq!(schema["description"], text);
        assert_eq!(schema["parameters"]["properties"]["timeout"]["minimum"], 0);
        assert_eq!(schema["parameters"]["required"], json!([]));
    }
    #[test]
    fn an_mcp_call_lists_describes_or_calls() {
        let tool = |name: &str, arguments: &str, mcp| call(name, arguments).tool(false, mcp, false);
        let mcp = |arguments: &str| match tool("mcp", arguments, true) {
            Ok(Tool::Mcp(args)) => Ok(mcp_text(&args)),
            Ok(Tool::Shell(_) | Tool::Agent(_)) => panic!("not mcp"),
            Err(why) => Err(why),
        };
        for (arguments, text) in cases(
            r#"
            {"server":"git"} => git
            {"server":"git","tool":"log.v2"} => git log.v2
            {"server":"git","tool":"log","arguments":{"n":1},"timeout":5,"store":"l"} => git log {"n":1}
            {"server":"git","tool":"log","load":"args"} => git log < "args"
            {"server":"git","tool":"log","load":"skills/a/b.json"} => git log < "skills/a/b.json"
            {"server":"git","tool":null} => git
            "#,
        ) {
            assert_eq!(mcp(arguments).unwrap(), text, "{arguments}");
        }
        for (arguments, why) in cases(
            r#"
            {} => server is missing: give the name of an MCP server
            {"server":"a b"} => server must be a server's name, not "a b"
            {"server":"git","tool":7} => tool must be a tool's name, not 7
            {"server":"git","tool":"t","arguments":[]} => arguments must be an object, {} for none, not an array
            {"server":"git","arguments":{}} => arguments need a tool to call: give tool too
            {"server":"git","load":"a"} => load needs a tool to call: give tool too
            {"server":"git","tool":"t","arguments":{},"load":"a"} => load and arguments do not go together: load holds the arguments
            {"server":"git","command":"ls"} => unknown argument "command"; the arguments are ["server", "tool", "arguments", "load", "timeout", "store"]
            {"server":"git","timeout":0} => timeout must be a whole number from 1 to 1800, not 0
            "#,
        ) {
            assert_eq!(mcp(arguments), Err(why.into()), "{arguments}");
        }
        // Where `mcp` was not offered, it is an unknown tool.
        let unknown = tool("mcp", r#"{"server":"git"}"#, false).unwrap_err();
        assert_eq!(unknown, r#"unknown tool "mcp"; the only tool is shell"#);
        let unknown = tool("web", "{}", true).unwrap_err();
        assert_eq!(
            unknown,
            r#"unknown tool "web"; the tools are shell and mcp"#
        );
        // Its schema names the servers, or says there is none: see
        // the_tool_texts_are_the_built_in_bytes for its description.
        let schema = mcp_schema(MCP, &["git", "files"], 60);
        assert_eq!(schema["name"], "mcp");
        let parameters = &schema["parameters"];
        assert_eq!(parameters["required"], json!(["server"]));
        assert_eq!(parameters["properties"]["arguments"]["type"], "object");
        // Once a conversation called it, it stays declared.
        let mut reply = Message::text(Role::Assistant, String::new());
        assert!(!used(std::slice::from_ref(&reply), "mcp"));
        reply.tool_calls.push(call("mcp", "{}"));
        assert!(used(&[reply], "mcp"));
    }

    #[test]
    fn the_tool_texts_are_the_built_in_bytes() {
        const RULES: &str = "Read `load` directly without a command, or run a command: get its exit status, then stdout and \
            stderr merged. Each call is a new process: cd, variables and background \
            jobs end with it. Calls in a reply run in order; make each step its own \
            call, chaining with && only a step that needs the one before. No \
            terminal, and stdin is empty unless `load` is set: avoid prompts and \
            pagers. Long output is cut in the middle; the result names what to \
            `load` for all of it.";
        let literal = shell_schema(SHELL, 60, &[], "");
        let seen = " The user sees each command and how it ended, not its output. \
            At most 16 calls per reply.";
        assert_eq!(literal["description"], format!("{RULES}{seen}"));
        const TOOLS: &str = "Use an MCP server's tools: `server` alone lists them; \
            with `tool`, describes one; with `arguments` or `load`, calls it. Calls \
            in a reply run in order.";
        let listed = mcp_schema(MCP, &["git", "files"], 60);
        assert_eq!(
            listed["description"],
            format!("{TOOLS} Servers: git, files.")
        );
        let none = mcp_schema(MCP, &[], 60);
        assert_eq!(
            none["description"],
            format!("{TOOLS} No servers available.")
        );
        assert_eq!(
            listed["parameters"]["properties"]["arguments"]["description"],
            "Tool arguments; {} for none."
        );
        // Leaving `timeout` out means the server's default for mcp, and the
        // file's for a command.
        let timeout =
            |schema: &Value| schema["parameters"]["properties"]["timeout"]["description"].clone();
        assert_eq!(
            timeout(&listed),
            "Seconds before the call is stopped, restarting the server; default: the server's, else 60."
        );
        assert_eq!(
            timeout(&literal),
            "Seconds before the call is stopped; default 60."
        );
    }

    #[test]
    fn the_mcp_declaration_stays_small() {
        // Every request of a profile with servers carries it: 866 bytes once
        // its texts held only what the model needs. Growth needs a reason.
        const BOUND: usize = 900;
        let now = mcp_schema(MCP, &[], 60).to_string().len();
        assert!(now <= BOUND, "{now} bytes, past {BOUND}");
    }

    #[test]
    fn incremental_transcript_requires_ordered_results_and_globally_unique_ids() {
        let call = |id: &str| Call::shell(id.into(), r#"{"command":"pwd"}"#.into());
        let mut assistant = Message::text(Role::Assistant, String::new());
        assistant.tool_calls = vec![call("one"), call("two")];
        let result = ToolResult::skipped(Skip::NotRun);
        let tool = |id: &str| Message::tool(id.into(), result.clone(), "not run".into());
        let mut transcript = Transcript::new([&assistant]).unwrap();
        assert_eq!(transcript.pending().len(), 2);
        assert!(transcript.push(&tool("two")).is_err());
        let messages = [assistant.clone(), tool("one"), tool("two")];
        let mut transcript = Transcript::new(&messages).unwrap();
        let duplicate = transcript.push(&assistant).unwrap_err();
        assert_eq!(duplicate.name(), "DuplicateToolCall");
        let user = Message::text(Role::User, "next".into());
        let mut transcript = Transcript::new([&assistant]).unwrap();
        assert_eq!(
            transcript.push(&user).unwrap_err().name(),
            "InvalidTranscript"
        );
    }

    #[test]
    fn the_shell_tool_names_the_sessions_shell_and_no_other_tool_changes() {
        let shell: crate::argv::Argv = vec!["env".into(), "-C".into(), "/srv/a b".into()]
            .try_into()
            .unwrap();
        let other = json!({"name": "mcp", "description": "servers"});
        let tools = placed(&[shell_schema(SHELL, 60, &[], ""), other.clone()], &shell);
        let text = tools[0]["description"].as_str().unwrap();
        assert!(text.ends_with(" Commands run as the last argument of `env -C '/srv/a b'`."));
        assert_eq!(tools[1], other);
        // Mounts stand in a paragraph of their own, before the facts.
        let mounted = shell_schema("Run.", 60, &[], "Mounted: a.\n- a/x/SKILL.md: X.\n");
        let text = mounted["description"].as_str().unwrap();
        assert!(text.starts_with("Run.\n\nMounted: a.\n- a/x/SKILL.md: X.\n\nThe user sees"));
    }
}
