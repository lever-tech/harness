//! The conversation: messages, the shell calls in them, and their results, in
//! an order the transcript checks.
use crate::{
    error::{Error, Result},
    json, text,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};

/// Calls a reply may hold. Only the first `RUN_LIMIT` may run.
pub const CALL_LIMIT: usize = 64;
pub const RUN_LIMIT: usize = 16;
pub const ARGUMENT_LIMIT: usize = 64 * 1024;
/// Bytes of one command: room for a whole file in a heredoc.
pub const COMMAND_LIMIT: usize = 60 * 1024;
/// The longest time limit a call may ask for.
pub const TIMEOUT_LIMIT: u32 = 1_800_000;
/// Bytes of the reason an `invalid` result gives.
pub const REASON_LIMIT: usize = 1024;
pub const TEXT_LIMIT: usize = 1024 * 1024;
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
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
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
    /// The shell arguments, or why the call cannot run, in words for the model.
    pub fn arguments(&self) -> std::result::Result<Arguments, String> {
        let name = &self.function.name;
        if name != "shell" {
            return Err(format!("unknown tool {name:?}; the only tool is shell"));
        }
        let value = json::strict(self.function.arguments.as_bytes())
            .map_err(|e| format!("invalid arguments: {e}"))?;
        let Value::Object(mut fields) = value else {
            return Err("the arguments must be a JSON object".into());
        };
        if let Some(name) = fields
            .keys()
            .find(|name| !ARGUMENTS.contains(&name.as_str()))
        {
            let name = text::prefix(name, 64);
            return Err(format!(
                "unknown argument {name:?}; the arguments are {ARGUMENTS:?}"
            ));
        }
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
        // A missing or empty cwd is the working directory.
        let cwd = match take("cwd") {
            None => ".".into(),
            Some(Value::String(cwd)) if cwd.is_empty() => ".".into(),
            Some(Value::String(cwd)) if text::valid(&cwd, 4096) => cwd,
            Some(Value::String(_)) => {
                return Err("cwd must be at most 4096 bytes, without NUL".into());
            }
            Some(other) => return Err(format!("cwd must be a string, not {}", kind(&other))),
        };
        let timeout_ms = match take("timeout_ms") {
            None => None,
            Some(value) => {
                let ms = (value.as_f64()).filter(|ms| ms.fract() == 0.0);
                match ms.filter(|ms| (1.0..=TIMEOUT_LIMIT.into()).contains(ms)) {
                    Some(ms) => Some(ms as u32),
                    None => {
                        return Err(format!(
                            "timeout_ms must be a whole number from 1 to {TIMEOUT_LIMIT}, not {}",
                            text::prefix(&value.to_string(), 64)
                        ));
                    }
                }
            }
        };
        Ok(Arguments {
            command,
            cwd,
            timeout_ms,
        })
    }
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
        return Err("passed 64 KiB".into());
    }
    match json::strict(arguments.as_bytes()) {
        Ok(value) if value.is_object() => Ok(()),
        Ok(_) => Err("are not a JSON object".into()),
        Err(error) => Err(format!("are not valid JSON ({error})")),
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Replay {
    pub output: Vec<Value>,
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
    /// Chat wire only: the reasoning trace exactly as streamed and displayed.
    /// Stored with the assistant message and replayed on later requests. The
    /// Responses wire keeps reasoning inside the opaque replay item instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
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
/// How a call ended. The first eight come from the executor.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Exited,
    Signaled,
    Cancelled,
    Timeout,
    OutputLimit,
    SpawnFailed,
    CaptureFailed,
    CleanupFailed,
    /// The harness failed before or while running it; see `error`.
    Failed,
    /// The process stopped while the call was pending. It may have run.
    Interrupted,
    Denied,
    Declined,
    ApprovalRequired,
    NotRun,
    /// The call cannot run, for the reason in `error`.
    Invalid,
    /// The user wrote or changed this result.
    Edited,
}
impl Status {
    /// Why a batch stops after a call that ended like this: the user stopped
    /// it, or the harness lost its output or processes. Anything else, a
    /// timeout included, goes back to the model.
    pub fn error(self) -> Option<Error> {
        let name = match self {
            Self::Cancelled => "Cancelled",
            Self::CaptureFailed => "CaptureFailed",
            Self::CleanupFailed => "CleanupFailed",
            _ => return None,
        };
        Some(Error::new(name))
    }
    /// Statuses of a call that policy let run.
    pub fn ran(self) -> bool {
        !matches!(
            self,
            Self::Interrupted
                | Self::Denied
                | Self::Declined
                | Self::ApprovalRequired
                | Self::NotRun
                | Self::Invalid
                | Self::Edited
        )
    }
}
/// What happened to one call, kept beside the text the model reads.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolResult {
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// Bytes of output, all kept in `artifact`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub output_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<String>,
    /// The harness error behind `failed`, or why an `invalid` call cannot run.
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
            exit_code: None,
            signal: None,
            output_bytes: 0,
            artifact: None,
            error: None,
        }
    }
    /// A call that cannot run, and why.
    pub fn invalid(reason: &str) -> Self {
        Self {
            error: Some(text::prefix(reason, REASON_LIMIT).into()),
            ..Self::new(Status::Invalid)
        }
    }
    /// The first line the model reads: what happened, in words.
    pub fn headline(&self) -> String {
        let (code, signal) = (self.exit_code.unwrap_or(-1), self.signal.unwrap_or(0));
        match self.status {
            Status::Exited => format!("exit {code}"),
            Status::Signaled => format!("killed by signal {signal}"),
            Status::Cancelled => "cancelled by the user".into(),
            Status::Timeout => "timed out".into(),
            Status::OutputLimit => "stopped: output passed 16 MiB".into(),
            Status::SpawnFailed => "the shell failed to start".into(),
            Status::CaptureFailed => "reading the output failed".into(),
            Status::CleanupFailed => "stopping the process group failed".into(),
            Status::Failed => format!("failed: {}", self.error.as_deref().unwrap_or("error")),
            Status::Interrupted => {
                "interrupted: the harness stopped while this call was pending; it may have run"
                    .into()
            }
            Status::Denied => "not run: denied by policy".into(),
            Status::Declined => "not run: the user declined".into(),
            Status::ApprovalRequired => "not run: it needs the user's approval".into(),
            Status::NotRun => "not run".into(),
            Status::Invalid => format!("not run: {}", self.error.as_deref().unwrap_or("invalid")),
            Status::Edited => "edited".into(),
        }
    }
}
/// The shell call's arguments; `cwd` is `.` when left out.
#[derive(Debug)]
pub struct Arguments {
    pub command: String,
    pub cwd: String,
    pub timeout_ms: Option<u32>,
}
const ARGUMENTS: [&str; 3] = ["command", "cwd", "timeout_ms"];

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
        if (message.reasoning.is_some() && message.role != Role::Assistant)
            || (message.prompt.is_some() && message.role != Role::User)
            || (message.result.is_some() != (message.role == Role::Tool))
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
/// The one tool. `timeout_ms` is the default time limit.
pub fn shell_schema(timeout_ms: u32) -> Value {
    let description = format!(
        "Run shell code and get its exit status, then stdout and stderr together. \
         Each call is a new process: cd, variables, and background jobs end with it, \
         so chain steps with && or set cwd. Stdin is empty and there is no terminal: \
         use flags that do not ask or page. Calls in one reply run in order, at most \
         {RUN_LIMIT}. Long output is cut in the middle, and the result names the file \
         with all of it. This tool can be batched for greater efficency"
    );
    json!({"name":"shell","description":description,"parameters":{
        "type":"object","properties":{
            "command":{"type":"string","description":"Shell code to run, as one string."},
            "cwd":{"type":"string","description":"Directory to run in, relative to the working directory. Leave out to use the working directory."},
            "timeout_ms":{"type":"integer","minimum":1,"maximum":TIMEOUT_LIMIT,"description":format!("Time limit in milliseconds. Leave out for {timeout_ms}.")}
        },
        "required":["command"],"additionalProperties":false
    }})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_missing_or_empty_cwd_is_the_working_directory() {
        for arguments in [r#"{"command":"pwd"}"#, r#"{"command":"pwd","cwd":""}"#] {
            let args = Call::shell("c".into(), arguments.into())
                .arguments()
                .unwrap();
            assert_eq!(args.cwd, ".");
        }
        let args = |arguments: &str| Call::shell("c".into(), arguments.into()).arguments();
        let args = |arguments: &str| args(arguments).map(|a| (a.command, a.cwd, a.timeout_ms));
        assert_eq!(
            args(r#"{"command":"ls","cwd":null,"timeout_ms":null}"#),
            Ok(("ls".into(), ".".into(), None))
        );
        assert_eq!(
            args(r#"{"command":"ls","cwd":"src","timeout_ms":5000.0}"#),
            Ok(("ls".into(), "src".into(), Some(5000)))
        );
        let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT));
        assert!(args(&long).is_ok());
        for (arguments, error) in [
            (
                r#"{"command":"pwd","cwd":"\u0000"}"#,
                "cwd must be at most 4096 bytes, without NUL",
            ),
            (
                r#"{"cwd":"."}"#,
                "command is missing: give shell code as one string",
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
                r#"{"command":"ls","cwd":1}"#,
                "cwd must be a string, not a number",
            ),
            (
                r#"{"command":"ls","timeout_ms":"60s"}"#,
                r#"timeout_ms must be a whole number from 1 to 1800000, not "60s""#,
            ),
            (
                r#"{"command":"ls","timeout_ms":0}"#,
                "timeout_ms must be a whole number from 1 to 1800000, not 0",
            ),
            (
                r#"{"command":"ls","dir":"."}"#,
                r#"unknown argument "dir"; the arguments are ["command", "cwd", "timeout_ms"]"#,
            ),
        ] {
            assert_eq!(args(arguments).unwrap_err(), error, "{arguments}");
        }
        let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT + 1));
        assert!(args(&long).is_err());
    }
    #[test]
    fn incremental_transcript_requires_ordered_results_and_globally_unique_ids() {
        let call = |id: &str| Call::shell(id.into(), r#"{"command":"pwd","cwd":"."}"#.into());
        let mut assistant = Message::text(Role::Assistant, String::new());
        assistant.tool_calls = vec![call("one"), call("two")];
        let result = ToolResult::new(Status::NotRun);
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
