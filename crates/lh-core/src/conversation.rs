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
/// Bytes of the one-sentence description shown in place of the command.
const DESCRIPTION_LIMIT: usize = 512;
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
            Some(Value::String(command)) if text::valid(&command, COMMAND_LIMIT) => command,
            Some(Value::String(_)) => {
                return Err(format!(
                    "command must be 1 to {COMMAND_LIMIT} bytes, without NUL"
                ));
            }
            None => return Err("command is missing: give shell code as one string".into()),
            Some(other) => {
                return Err(format!(
                    "command must be one string of shell code, such as \"ls -la\", not {}",
                    kind(&other)
                ));
            }
        };
        let description = description(take("description"))?;
        let timeout = timeout(take("timeout"))?;
        let input = match take("input") {
            None => None,
            Some(Value::String(name)) if named(&name) => Some(name),
            Some(other) => {
                return Err(format!(
                    "input must be a saved output's name or number, not {}",
                    text::prefix(&other.to_string(), 80)
                ));
            }
        };
        let output = output(take("output"))?;
        let view = match take("view") {
            None => false,
            Some(Value::Bool(view)) => view,
            Some(_) => return Err("view must be true or false".into()),
        };
        if view && output.is_some() {
            return Err("output and view do not go together: view's stdout is a file".into());
        }
        Ok(Arguments {
            command,
            description,
            timeout,
            input,
            output,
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
        Ok(McpArguments {
            server,
            tool,
            arguments,
            description: description(take("description"))?,
            timeout: timeout(take("timeout"))?,
            output: output(take("output"))?,
        })
    }
    /// The `agent` arguments, or why the call cannot run: `wait` waits,
    /// `stop` stops, else it sends `prompt` to the child `name`.
    fn agent(&self) -> std::result::Result<AgentArguments, String> {
        let mut fields = self.fields(&AGENT_ARGUMENTS)?;
        let mut take = |name| fields.remove(name).filter(|value| !value.is_null());
        let (wait, stop, timeout) = (take("wait"), take("stop"), take("timeout"));
        let (name, profile, prompt, input) =
            (take("name"), take("profile"), take("prompt"), take("input"));
        let (description, output) = (description(take("description"))?, output(take("output"))?);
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
                    ("input", &input),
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
                    ("input", &input),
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
            let input = match input {
                None => None,
                Some(Value::String(name)) if named(&name) => Some(name),
                Some(other) => {
                    return Err(format!(
                        "input must be a saved output's name or number, not {}",
                        text::prefix(&other.to_string(), 80)
                    ));
                }
            };
            AgentAction::Send {
                name,
                profile,
                prompt,
                input,
            }
        };
        Ok(AgentArguments {
            action,
            description,
            output,
        })
    }
    /// The arguments as an object of only `known` fields.
    fn fields(&self, known: &[&str]) -> std::result::Result<Map<String, Value>, String> {
        let value = json::strict(self.function.arguments.as_bytes())
            .map_err(|e| format!("invalid arguments: {e}"))?;
        let Value::Object(fields) = value else {
            return Err("the arguments must be a JSON object".into());
        };
        if let Some(name) = fields.keys().find(|name| !known.contains(&name.as_str())) {
            let name = text::prefix(name, 64);
            return Err(format!(
                "unknown argument {name:?}; the arguments are {known:?}"
            ));
        }
        Ok(fields)
    }
    /// The name a call saves its output under, when its arguments hold a
    /// valid one, whatever else is wrong with them: a call that cannot run
    /// still leaves the name referring to nothing.
    pub fn output(&self) -> Option<String> {
        let value = json::strict(self.function.arguments.as_bytes()).ok()?;
        let name = value.get("output")?.as_str()?;
        (named(name) && !number(name)).then(|| name.into())
    }
}
/// The longest name of a saved output.
pub const NAME_LIMIT: usize = 64;
/// A saved output's name or number: 1 to `NAME_LIMIT` of A-Z a-z 0-9 _ . -.
fn named(name: &str) -> bool {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"_.-".contains(&b);
    (1..=NAME_LIMIT).contains(&name.len()) && name.bytes().all(plain)
}
/// Only digits: the number of an output, never a name a call gives.
pub fn number(name: &str) -> bool {
    name.bytes().all(|b| b.is_ascii_digit())
}
/// What a JSON value is, in words.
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
/// The one sentence shown in place of a call; empty when left out.
fn description(value: Option<Value>) -> std::result::Result<String, String> {
    match value {
        None => Ok(String::new()),
        Some(Value::String(description)) if text::valid(&description, DESCRIPTION_LIMIT) => {
            Ok(description)
        }
        Some(Value::String(_)) => Err(format!(
            "description must be 1 to {DESCRIPTION_LIMIT} bytes, without NUL"
        )),
        Some(other) => Err(format!(
            "description must be a string, not {}",
            kind(&other)
        )),
    }
}
/// A call's own time limit, if it gave one.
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
/// The name a call saves its output under, if it gave one.
fn output(value: Option<Value>) -> std::result::Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(Value::String(name)) if named(&name) && !number(&name) => Ok(Some(name)),
        Some(Value::String(name)) if named(&name) => Err(format!(
            "output must not be only digits: numbers already name outputs, not {name:?}"
        )),
        Some(other) => Err(format!(
            "output must be 1 to {NAME_LIMIT} of A-Z a-z 0-9 _ . -, not {}",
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
/// of what the model sent. `long` means the stream sent more than was kept.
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
    /// User messages only: a prompt the harness sent from the config, not
    /// one the user typed. Never sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
    /// Tool and user messages only: files the model looks at, stored in the
    /// session directory. A tool message has at most one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Media>,
}
/// A prompt from the config.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Prompt {
    /// Asks for a summary: the assistant messages without calls that end its
    /// turn.
    Compact,
    /// Goes on with the turn a compaction cut.
    Resume,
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
    /// A user message the user wrote.
    pub fn typed(&self) -> bool {
        self.role == Role::User && self.prompt.is_none()
    }
    /// The result of the call `id`: its record and the text the model reads.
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
/// Why a call was skipped.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Skip {
    Denied,
    Declined,
    ApprovalRequired,
    /// The turn stopped before it ran.
    NotRun,
    /// It cannot run, for the reason in `error`.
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
        }
    }
    pub fn skipped(reason: Skip) -> Self {
        Self {
            reason: Some(reason),
            ..Self::new(Status::Skipped)
        }
    }
    /// A call that cannot run, and why.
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
            (Status::Cancelled, _) => Some(Error::new("Cancelled")),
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
    pub command: String,
    /// One sentence shown to the user instead of the command; empty when a
    /// model left it out.
    pub description: String,
    pub timeout: Option<u32>,
    /// A saved output's name or number, read whole as stdin.
    pub input: Option<String>,
    /// The name the whole output is saved under, instead of being read.
    pub output: Option<String>,
    /// Stdout is a file to look at.
    pub view: bool,
}
/// The `mcp` call's arguments: `server` alone lists its tools, with `tool`
/// it describes one, and with `arguments` too it calls it.
#[derive(Debug)]
pub struct McpArguments {
    pub server: String,
    pub tool: Option<String>,
    pub arguments: Option<Map<String, Value>>,
    pub description: String,
    pub timeout: Option<u32>,
    pub output: Option<String>,
}
/// An `mcp` call in one line, for people: its server, its tool, and its
/// arguments as JSON.
pub fn mcp_text(args: &McpArguments) -> String {
    let mut text = args.server.clone();
    if let Some(tool) = &args.tool {
        text = text + " " + tool;
    }
    if let Some(arguments) = &args.arguments {
        text = text + " " + &Value::Object(arguments.clone()).to_string();
    }
    text
}
const MCP_ARGUMENTS: [&str; 6] = [
    "server",
    "tool",
    "arguments",
    "description",
    "timeout",
    "output",
];
/// The `agent` call's arguments: what it does, and as other calls, its
/// description and the name its result is saved under.
#[derive(Clone, Debug)]
pub struct AgentArguments {
    pub action: AgentAction,
    pub description: String,
    pub output: Option<String>,
}
#[derive(Clone, Debug, PartialEq)]
pub enum AgentAction {
    /// Start the child `name` with `profile`, or send it the next message.
    /// `input` is a saved output added to the prompt.
    Send {
        name: String,
        profile: Option<String>,
        prompt: String,
        input: Option<String>,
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
const AGENT_ARGUMENTS: [&str; 9] = [
    "name",
    "profile",
    "prompt",
    "input",
    "wait",
    "timeout",
    "stop",
    "description",
    "output",
];
/// A call's arguments, by its tool.
#[derive(Debug)]
pub enum Tool {
    Shell(Arguments),
    Mcp(McpArguments),
    Agent(AgentArguments),
}
/// `view` last: it is offered only to models that take files.
const ARGUMENTS: [&str; 6] = [
    "command",
    "description",
    "timeout",
    "input",
    "output",
    "view",
];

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
    /// Calls of the last assistant message that have no result yet.
    pub fn pending(&self) -> &VecDeque<String> {
        &self.pending
    }
    pub fn push(&mut self, message: &Message) -> Result<()> {
        self.check(message)?;
        if message.role == Role::Tool {
            self.pending.pop_front();
        }
        for call in &message.tool_calls {
            self.ids.insert(call.id.clone());
            self.pending.push_back(call.id.clone());
        }
        Ok(())
    }
    /// Whether `push` would take the message.
    pub fn check(&self, message: &Message) -> Result<()> {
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
            || (message.prompt.is_some() && message.role != Role::User)
            || (message.result.is_some() != (message.role == Role::Tool))
            || message.files.len() > files
            || !message.files.iter().all(Media::valid)
        {
            return Err(Error::new("InvalidTranscript"));
        }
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
/// The shell tool: `text`, then what the user sees of each call and how many
/// calls run in one reply. `timeout` is the default time limit, in seconds,
/// that a call's own `timeout` overrides. `described` means the user reads
/// each call's one-sentence description, so it is required; otherwise the
/// command itself is what the user sees, and the field is neither offered nor
/// mentioned to the model. `view` is offered only with `media`, the types the
/// model takes, and names only those.
pub fn shell_schema(text: &str, timeout: u32, described: bool, media: &[Kind]) -> Value {
    let seen = if described {
        "The user sees only each call's `description` and how it ended, never \
         the command or its output, so write the description for the user."
    } else {
        "The user sees each command and how it ended, not its output."
    };
    let command = if described {
        "Shell code for this one step, as one string. The user does not see it."
    } else {
        "Shell code for this one step, as one string."
    };
    let description = format!(
        "{} {seen} At most {CALL_LIMIT} calls run in one reply.",
        text.trim_end()
    );
    let input = "A saved output, by its name or number, or a file the user \
                 attached, by its name, read whole as stdin: such as `jq`, `grep`, \
                 or `sed -n 100,200p` on it. Calls in one reply run in order, so a \
                 call can read the output of one before it.";
    let mut properties = json!({
        "command":{"type":"string","description":command},
        "input":{"type":"string","description":input},
    });
    shared(&mut properties, timeout, described);
    if let Some(first) = media.first() {
        let image = media.iter().find(|kind| kind.pixels());
        let (names, ext) = (media::names(media), image.unwrap_or(first).extension());
        let mut view = format!(
            "Set true to look at a file instead of reading text: the command writes \
             one {names} file to stdout, such as `cat chart.{ext}`. Convert other \
             formats in the same command, such as `magick photo.heic {ext}:-`."
        );
        if image.is_some() {
            view += " Tokens grow with pixels: scale down unless small detail matters.";
        }
        if media.contains(&Kind::Pdf) {
            view += " A PDF's tokens grow with its pages: send only the pages needed.";
        }
        view += " Stderr is read as text. One file per call: send several calls to see several.";
        properties["view"] = json!({"type":"boolean","description":view});
    }
    let required = if described {
        json!(["command", "description"])
    } else {
        json!(["command"])
    };
    json!({"name":"shell","description":description,"parameters":{
        "type":"object","properties":properties,"required":required,"additionalProperties":false
    }})
}
/// The fields shell and mcp share: `timeout`, `output`, and with
/// `described`, `description`.
fn shared(properties: &mut Value, timeout: u32, described: bool) {
    let output = format!(
        "Save the whole output under this name, for later calls' `input`, and \
         read only its size. For output you mean to process, not read. 1 to \
         {NAME_LIMIT} of A-Z a-z 0-9 _ . -, not only digits; a new call with the \
         same name replaces it."
    );
    properties["timeout"] = json!({"type":"integer","minimum":1,"maximum":TIMEOUT_LIMIT,"description":format!("How long the call may run, in seconds. Leave out for {timeout}.")});
    properties["output"] = json!({"type":"string","maxLength":NAME_LIMIT,"description":output});
    if described {
        properties["description"] = json!({"type":"string","maxLength":DESCRIPTION_LIMIT,"description":"One short sentence, shown to the user in place of the command: what this one step does and why, as dense and specific as possible."});
    }
}
/// The `mcp` tool: `text`, then the MCP `servers` the profile names; with
/// none, it says so, for a conversation that already called it.
pub fn mcp_schema(text: &str, servers: &[&str], timeout: u32, described: bool) -> Value {
    let servers = match servers {
        [] => "No server is available now.".into(),
        servers => format!("Servers: {}.", servers.join(", ")),
    };
    let description = format!("{} {servers}", text.trim_end());
    let mut properties = json!({
        "server":{"type":"string","description":"The server's name."},
        "tool":{"type":"string","description":"A tool's name, from the list."},
        "arguments":{"type":"object","description":"The tool's arguments, as its input schema says; {} for none."},
    });
    shared(&mut properties, timeout, described);
    let required = if described {
        json!(["server", "description"])
    } else {
        json!(["server"])
    };
    json!({"name":"mcp","description":description,"parameters":{
        "type":"object","properties":properties,"required":required,"additionalProperties":false
    }})
}
/// The `agent` tool: `text`, then the `profiles` a child may run with and
/// how many children of this session may run at once, `cap`.
pub fn agent_schema(text: &str, profiles: &[String], cap: u32, described: bool) -> Value {
    let profiles = match profiles {
        [] => "No profile is available now.".into(),
        profiles => format!(
            "Profiles: {}. At most {cap} children run at once.",
            profiles.join(", ")
        ),
    };
    let description = format!("{} {profiles}", text.trim_end());
    let mut properties = json!({
        "name":{"type":"string","maxLength":64,"description":"The child's name, 1 to 64 of A-Z a-z 0-9 _ -: a new name starts a child, a known one sends it the next message."},
        "profile":{"type":"string","description":"The profile a new child runs with, from the list. Leave out for a known child."},
        "prompt":{"type":"string","description":"The message to the child, complete enough to need no questions."},
        "input":{"type":"string","description":"A saved output, by its name or number, added after the prompt."},
        "wait":{"type":"array","items":{"type":"string"},"description":"Children to wait for until each is idle, [] for all: the result has each one's answer."},
        "stop":{"type":"boolean","description":"true stops the named child's current turn."},
    });
    shared(&mut properties, 0, described);
    properties["timeout"] = json!({"type":"integer","minimum":0,"maximum":TIMEOUT_LIMIT,"description":"With wait, how many seconds to wait at most; 0 reads how each child stands without waiting. Leave out to wait until they are idle."});
    let required = if described {
        json!(["description"])
    } else {
        json!([])
    };
    json!({"name":"agent","description":description,"parameters":{
        "type":"object","properties":properties,"required":required,"additionalProperties":false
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
    // The prompts are the root package's, beside the config that names
    // them; the schema and the text it documents are checked together.
    const SHELL: &str = include_str!("../../../src/prompts/shell.md");
    const MCP: &str = include_str!("../../../src/prompts/mcp.md");
    #[test]
    fn the_arguments_are_the_command_and_an_optional_timeout() {
        let args = |arguments: &str| Call::shell("c".into(), arguments.into()).arguments(false);
        let args = |arguments: &str| args(arguments).map(|a| (a.command, a.timeout));
        assert_eq!(
            args(r#"{"command":"ls","timeout":null}"#),
            Ok(("ls".into(), None))
        );
        assert_eq!(
            args(r#"{"command":"ls","timeout":30.0}"#),
            Ok(("ls".into(), Some(30)))
        );
        let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT));
        assert!(args(&long).is_ok());
        for (arguments, error) in [
            (r#"{}"#, "command is missing: give shell code as one string"),
            (
                r#"{"cwd":"."}"#,
                r#"unknown argument "cwd"; the arguments are ["command", "description", "timeout", "input", "output"]"#,
            ),
            (
                r#"{"command":["ls","-la"]}"#,
                r#"command must be one string of shell code, such as "ls -la", not an array"#,
            ),
            (
                r#"{"command":""}"#,
                "command must be 1 to 61440 bytes, without NUL",
            ),
            (
                r#"{"command":"ls","timeout":"60s"}"#,
                r#"timeout must be a whole number from 1 to 1800, not "60s""#,
            ),
            (
                r#"{"command":"ls","timeout":0}"#,
                "timeout must be a whole number from 1 to 1800, not 0",
            ),
            (
                r#"{"command":"ls","timeout":1801}"#,
                "timeout must be a whole number from 1 to 1800, not 1801",
            ),
            (
                r#"{"command":"ls","dir":"."}"#,
                r#"unknown argument "dir"; the arguments are ["command", "description", "timeout", "input", "output"]"#,
            ),
        ] {
            assert_eq!(args(arguments).unwrap_err(), error, "{arguments}");
        }
        let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT + 1));
        assert!(args(&long).is_err());
    }
    #[test]
    fn input_and_output_are_names_or_numbers() {
        let call = |arguments: &str| Call::shell("c".into(), arguments.into());
        let args = |arguments: &str| call(arguments).arguments(true).map(|a| (a.input, a.output));
        let long = "n".repeat(NAME_LIMIT);
        let named = format!(r#"{{"command":"wc","input":"3","output":"{long}"}}"#);
        assert_eq!(args(&named), Ok((Some("3".into()), Some(long.clone()))));
        assert_eq!(call(&named).output(), Some(long));
        assert_eq!(
            args(r#"{"command":"wc","input":"a-1.b_C","output":null}"#),
            Ok((Some("a-1.b_C".into()), None))
        );
        for (arguments, error) in [
            (
                r#"{"command":"ls","output":"12"}"#,
                r#"output must not be only digits: numbers already name outputs, not "12""#,
            ),
            (
                r#"{"command":"ls","output":"a b"}"#,
                r#"output must be 1 to 64 of A-Z a-z 0-9 _ . -, not "a b""#,
            ),
            (
                r#"{"command":"ls","output":""}"#,
                r#"output must be 1 to 64 of A-Z a-z 0-9 _ . -, not """#,
            ),
            (
                r#"{"command":"ls","input":"../x"}"#,
                r#"input must be a saved output's name or number, not "../x""#,
            ),
            (
                r#"{"command":"ls","input":3}"#,
                "input must be a saved output's name or number, not 3",
            ),
            (
                r#"{"command":"cat a.png","view":true,"output":"a"}"#,
                "output and view do not go together: view's stdout is a file",
            ),
        ] {
            assert_eq!(args(arguments).unwrap_err(), error, "{arguments}");
        }
        let long = format!(
            r#"{{"command":"ls","output":"{}"}}"#,
            "n".repeat(NAME_LIMIT + 1)
        );
        assert!(args(&long).is_err() && call(&long).output().is_none());
        // A name is a name even when the rest is wrong; a number never is.
        assert_eq!(call(r#"{"output":"a"}"#).output(), Some("a".into()));
        assert_eq!(call(r#"{"command":"ls","output":"7"}"#).output(), None);
        assert!(args(r#"{"command":"cat a.png","view":true,"input":"a"}"#).is_ok());
    }
    #[test]
    fn view_is_an_argument_only_where_it_was_offered() {
        let args =
            |arguments: &str, view| Call::shell("c".into(), arguments.into()).arguments(view);
        let viewed = |arguments: &str| args(arguments, true).map(|a| a.view);
        assert_eq!(viewed(r#"{"command":"cat a.png","view":true}"#), Ok(true));
        assert_eq!(viewed(r#"{"command":"ls","view":false}"#), Ok(false));
        assert_eq!(viewed(r#"{"command":"ls","view":null}"#), Ok(false));
        assert_eq!(
            viewed(r#"{"command":"ls","view":"true"}"#),
            Err("view must be true or false".into())
        );
        assert_eq!(
            viewed(r#"{"command":"ls","cwd":"."}"#).unwrap_err(),
            r#"unknown argument "cwd"; the arguments are ["command", "description", "timeout", "input", "output", "view"]"#
        );
        assert_eq!(
            args(r#"{"command":"cat a.png","view":true}"#, false).unwrap_err(),
            r#"unknown argument "view"; the arguments are ["command", "description", "timeout", "input", "output"]"#
        );
        let schema = shell_schema(SHELL, 60, false, &[Kind::Jpeg, Kind::Webp]);
        let view = schema["parameters"]["properties"]["view"]["description"]
            .as_str()
            .unwrap();
        assert!(view.contains("one JPEG or WebP file to stdout, such as `cat chart.jpg`"));
        assert!(view.contains("`magick photo.heic jpg:-`"));
        assert!(view.contains("pixels") && !view.contains("PDF"));
        let schema = shell_schema(SHELL, 60, false, &[Kind::Pdf, Kind::Png]);
        let view = schema["parameters"]["properties"]["view"]["description"].to_string();
        assert!(view.contains("one PDF or PNG file to stdout, such as `cat chart.png`"));
        assert!(view.contains("its pages") && view.contains("pixels"));
        let text = shell_schema(SHELL, 60, false, &[]).to_string();
        assert!(!text.contains("view") && !text.contains("PNG"), "{text}");
    }
    #[test]
    fn an_agent_call_sends_waits_or_stops() {
        let agent = |arguments: &str| {
            let mut call = Call::shell("c".into(), arguments.into());
            call.function.name = "agent".into();
            match call.tool(false, false, true) {
                Ok(Tool::Agent(args)) => Ok((args.action.clone(), agent_text(&args.action))),
                Ok(_) => panic!("not agent"),
                Err(why) => Err(why),
            }
        };
        let send = agent(r#"{"name":"rev-1","profile":"cheap","prompt":"look","input":"3"}"#);
        assert_eq!(
            send.unwrap(),
            (
                AgentAction::Send {
                    name: "rev-1".into(),
                    profile: Some("cheap".into()),
                    prompt: "look".into(),
                    input: Some("3".into())
                },
                "rev-1 (cheap): look".into()
            )
        );
        let wait = agent(r#"{"wait":["a","b"],"timeout":0,"output":"w"}"#).unwrap();
        assert_eq!(
            wait,
            (
                AgentAction::Wait {
                    names: vec!["a".into(), "b".into()],
                    timeout: Some(0)
                },
                "wait for a, b".into()
            )
        );
        assert_eq!(agent(r#"{"wait":[]}"#).unwrap().1, "wait for all");
        assert_eq!(
            agent(r#"{"name":"a","stop":true}"#).unwrap().0,
            AgentAction::Stop { name: "a".into() }
        );
        for (arguments, why) in [
            ("{}", "name is missing: give the child's name"),
            (
                r#"{"name":"a"}"#,
                "prompt is missing: give the message to the child, or wait or stop",
            ),
            (
                r#"{"name":"a/b","prompt":"x"}"#,
                r#"name must be 1 to 64 of A-Z a-z 0-9 _ -, not "a/b""#,
            ),
            (
                r#"{"wait":["a"],"prompt":"x"}"#,
                "wait and prompt do not go together",
            ),
            (
                r#"{"wait":"a"}"#,
                "wait must be an array of children's names, [] for all, not a string",
            ),
            (
                r#"{"wait":[],"timeout":1801}"#,
                "timeout must be a whole number from 0 to 1800, not 1801",
            ),
            (r#"{"name":"a","stop":false}"#, "stop must be true"),
            (
                r#"{"name":"a","prompt":"x","timeout":5}"#,
                "prompt and timeout do not go together",
            ),
            (
                r#"{"name":"a","prompt":""}"#,
                "prompt must be 1 to 256 KiB, without NUL",
            ),
        ] {
            assert_eq!(
                agent(arguments).map(|a| a.0),
                Err(why.into()),
                "{arguments}"
            );
        }
        let schema = agent_schema("Start.", &["cheap".into(), "strong".into()], 4, false);
        let text = schema["description"].as_str().unwrap();
        assert_eq!(
            text,
            "Start. Profiles: cheap, strong. At most 4 children run at once."
        );
        assert_eq!(schema["parameters"]["properties"]["timeout"]["minimum"], 0);
        assert_eq!(schema["parameters"]["required"], json!([]));
    }
    #[test]
    fn an_mcp_call_lists_describes_or_calls() {
        let tool = |name: &str, arguments: &str, mcp| {
            let mut call = Call::shell("c".into(), arguments.into());
            call.function.name = name.into();
            call.tool(false, mcp, false)
        };
        let mcp = |arguments: &str| match tool("mcp", arguments, true) {
            Ok(Tool::Mcp(args)) => Ok(mcp_text(&args)),
            Ok(Tool::Shell(_) | Tool::Agent(_)) => panic!("not mcp"),
            Err(why) => Err(why),
        };
        assert_eq!(mcp(r#"{"server":"git"}"#).unwrap(), "git");
        assert_eq!(
            mcp(r#"{"server":"git","tool":"log.v2"}"#).unwrap(),
            "git log.v2"
        );
        assert_eq!(
            mcp(r#"{"server":"git","tool":"log","arguments":{"n":1},"timeout":5,"output":"l"}"#)
                .unwrap(),
            r#"git log {"n":1}"#
        );
        assert_eq!(mcp(r#"{"server":"git","tool":null}"#).unwrap(), "git");
        for (arguments, why) in [
            ("{}", "server is missing: give the name of an MCP server"),
            (
                r#"{"server":"a b"}"#,
                r#"server must be a server's name, not "a b""#,
            ),
            (
                r#"{"server":"git","tool":7}"#,
                "tool must be a tool's name, not 7",
            ),
            (
                r#"{"server":"git","tool":"t","arguments":[]}"#,
                "arguments must be an object, {} for none, not an array",
            ),
            (
                r#"{"server":"git","arguments":{}}"#,
                "arguments need a tool to call: give tool too",
            ),
            (
                r#"{"server":"git","command":"ls"}"#,
                r#"unknown argument "command"; the arguments are ["server", "tool", "arguments", "description", "timeout", "output"]"#,
            ),
            (
                r#"{"server":"git","timeout":0}"#,
                "timeout must be a whole number from 1 to 1800, not 0",
            ),
        ] {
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
        // Its schema names the servers, or says there is none.
        let schema = mcp_schema(MCP, &["git", "files"], 60, true);
        assert_eq!(schema["name"], "mcp");
        let text = schema["description"].as_str().unwrap();
        assert!(text.contains("Servers: git, files."), "{text}");
        let parameters = &schema["parameters"];
        assert_eq!(parameters["required"], json!(["server", "description"]));
        assert_eq!(parameters["properties"]["arguments"]["type"], "object");
        let none = mcp_schema(MCP, &[], 60, false);
        assert!(
            none["description"]
                .as_str()
                .unwrap()
                .contains("No server is available now.")
        );
        assert_eq!(none["parameters"]["required"], json!(["server"]));
        assert!(
            none["parameters"]["properties"]
                .get("description")
                .is_none()
        );
        // Once a conversation called it, it stays declared.
        let mut reply = Message::text(Role::Assistant, String::new());
        assert!(!used(std::slice::from_ref(&reply), "mcp"));
        reply.tool_calls.push(Call {
            function: Function {
                name: "mcp".into(),
                arguments: "{}".into(),
            },
            ..Call::shell("c".into(), String::new())
        });
        assert!(used(&[reply], "mcp"));
    }
    #[test]
    fn the_schema_asks_for_descriptions_only_when_they_are_shown() {
        let described = shell_schema(SHELL, 60, true, &[]);
        let parameters = &described["parameters"];
        assert_eq!(parameters["required"], json!(["command", "description"]));
        assert_eq!(
            parameters["properties"]["description"]["maxLength"],
            json!(DESCRIPTION_LIMIT)
        );
        assert!(
            described["description"]
                .as_str()
                .unwrap()
                .contains("write the description")
        );
        let literal = shell_schema(SHELL, 60, false, &[]);
        let parameters = &literal["parameters"];
        assert_eq!(parameters["required"], json!(["command"]));
        assert!(parameters["properties"].get("description").is_none());
        let text = literal["description"].as_str().unwrap();
        assert!(!text.contains("description"), "{text}");
        assert!(text.contains("The user sees each command"), "{text}");
    }

    #[test]
    fn the_tool_texts_are_the_built_in_bytes() {
        const RULES: &str = "Run one shell command and get its exit status, then \
            stdout and stderr together. Each call is a new process: cd, variables, \
            and background jobs end with it. Send as many calls in one reply as the \
            work needs: they run in order, and the user sees each one on its own. \
            So split the work into one call per thing to do: give each independent \
            step its own call, and never merge several into one long command joined \
            with && or ;. A step that truly needs the one before it belongs in the \
            same call, chained with &&. Separate short calls are far easier for the \
            user to follow and check than one big command. There is no terminal, \
            and stdin is empty unless `input` is set: use flags that do not ask or \
            page. Long output is cut in the middle, and the result names the input \
            that holds all of it.";
        let shown = shell_schema(SHELL, 60, true, &[]);
        let seen = " The user sees only each call's `description` and how it ended, \
            never the command or its output, so write the description for the \
            user. At most 16 calls run in one reply.";
        assert_eq!(shown["description"], format!("{RULES}{seen}"));
        let literal = shell_schema(SHELL, 60, false, &[]);
        let seen = " The user sees each command and how it ended, not its output. \
            At most 16 calls run in one reply.";
        assert_eq!(literal["description"], format!("{RULES}{seen}"));
        const TOOLS: &str = "Use the tools of an MCP server. Give only `server` to \
            list its tools, add `tool` to read that tool's description and input \
            schema, and add `arguments` to call it. The result reads like a \
            command's output.";
        let listed = mcp_schema(MCP, &["git", "files"], 60, true);
        assert_eq!(
            listed["description"],
            format!("{TOOLS} Servers: git, files.")
        );
        let none = mcp_schema(MCP, &[], 60, false);
        let empty = format!("{TOOLS} No server is available now.");
        assert_eq!(none["description"], empty);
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
        assert_eq!(
            transcript.push(&assistant).unwrap_err().name(),
            "DuplicateToolCall"
        );
        let user = Message::text(Role::User, "next".into());
        let mut transcript = Transcript::new([&assistant]).unwrap();
        assert_eq!(
            transcript.push(&user).unwrap_err().name(),
            "InvalidTranscript"
        );
    }
}
