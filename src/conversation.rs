//! The conversation: messages, the shell calls in them, and their results, in
//! an order the transcript checks.
use crate::{
    error::{Error, Result},
    json,
    media::{self, Kind, Media},
    text,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
    /// The shell arguments, or why the call cannot run, in words for the
    /// model. `view` is an argument only where the model was offered it.
    pub fn arguments(&self, view: bool) -> std::result::Result<Arguments, String> {
        let name = &self.function.name;
        if name != "shell" {
            return Err(format!("unknown tool {name:?}; the only tool is shell"));
        }
        let value = json::strict(self.function.arguments.as_bytes())
            .map_err(|e| format!("invalid arguments: {e}"))?;
        let Value::Object(mut fields) = value else {
            return Err("the arguments must be a JSON object".into());
        };
        let known = &ARGUMENTS[..ARGUMENTS.len() - usize::from(!view)];
        if let Some(name) = fields.keys().find(|name| !known.contains(&name.as_str())) {
            let name = text::prefix(name, 64);
            return Err(format!(
                "unknown argument {name:?}; the arguments are {known:?}"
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
        let description = match take("description") {
            None => String::new(),
            Some(Value::String(description)) if text::valid(&description, DESCRIPTION_LIMIT) => {
                description
            }
            Some(Value::String(_)) => {
                return Err(format!(
                    "description must be 1 to {DESCRIPTION_LIMIT} bytes, without NUL"
                ));
            }
            Some(other) => {
                return Err(format!(
                    "description must be a string, not {}",
                    kind(&other)
                ));
            }
        };
        let timeout_s = match take("timeout_s") {
            None => None,
            Some(value) => {
                let s = (value.as_f64()).filter(|s| s.fract() == 0.0);
                match s.filter(|s| (1.0..=TIMEOUT_LIMIT.into()).contains(s)) {
                    Some(s) => Some(s as u32),
                    None => {
                        return Err(format!(
                            "timeout_s must be a whole number from 1 to {TIMEOUT_LIMIT}, not {}",
                            text::prefix(&value.to_string(), 64)
                        ));
                    }
                }
            }
        };
        let view = match take("view") {
            None => false,
            Some(Value::Bool(view)) => view,
            Some(_) => return Err("view must be true or false".into()),
        };
        Ok(Arguments {
            command,
            description,
            timeout_s,
            view,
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
        return Err(format!("passed {} KiB", ARGUMENT_LIMIT / 1024));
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
                _ => format!("failed: {}", error.unwrap_or("error")),
            },
            (Status::Interrupted, _) => {
                "interrupted: the harness stopped while this call was pending; it may have run"
                    .into()
            }
            (Status::Skipped, Some(Skip::Denied)) => "not run: denied by policy".into(),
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
/// The shell call's arguments; a missing `timeout_s` means the default.
#[derive(Debug)]
pub struct Arguments {
    pub command: String,
    /// One sentence shown to the user instead of the command; empty when a
    /// model left it out.
    pub description: String,
    pub timeout_s: Option<u32>,
    /// Stdout is a file to look at.
    pub view: bool,
}
/// `view` last: it is offered only to models that take files.
const ARGUMENTS: [&str; 4] = ["command", "description", "timeout_s", "view"];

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
/// The one tool. `timeout_s` is the default time limit, in seconds.
/// `described` means the user reads each call's one-sentence description, so
/// it is required; otherwise the command itself is what the user sees, and
/// the field is neither offered nor mentioned to the model. `view` is offered
/// only with `media`, the types the model takes, and names only those.
pub fn shell_schema(timeout_s: u32, described: bool, media: &[Kind]) -> Value {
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
        "Run one shell command and get its exit status, then stdout and stderr \
         together. Each call is a new process: cd, variables, and background jobs \
         end with it. Send as many calls in one reply as the work needs: they run \
         in order, at most {CALL_LIMIT}, and the user sees each one on its own. So \
         split the work into one call per thing to do: give each independent step \
         its own call, and never merge several into one long command joined with \
         && or ;. A step that truly needs the one before it belongs in the same \
         call, chained with &&. Separate short calls are far easier for the user \
         to follow and check than one big command. Stdin is empty and there is no \
         terminal: use flags that do not ask or page. {seen} Long output is cut in \
         the middle, and the result names the file with all of it."
    );
    let mut properties = json!({
        "command":{"type":"string","description":command},
        "timeout_s":{"type":"integer","minimum":1,"maximum":TIMEOUT_LIMIT,"description":format!("Time limit in seconds. Leave out for {timeout_s}.")}
    });
    if described {
        properties["description"] = json!({"type":"string","maxLength":DESCRIPTION_LIMIT,"description":"One short sentence, shown to the user in place of the command: what this one step does and why, as dense and specific as possible."});
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_arguments_are_the_command_and_an_optional_timeout() {
        let args = |arguments: &str| Call::shell("c".into(), arguments.into()).arguments(false);
        let args = |arguments: &str| args(arguments).map(|a| (a.command, a.timeout_s));
        assert_eq!(
            args(r#"{"command":"ls","timeout_s":null}"#),
            Ok(("ls".into(), None))
        );
        assert_eq!(
            args(r#"{"command":"ls","timeout_s":30.0}"#),
            Ok(("ls".into(), Some(30)))
        );
        let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT));
        assert!(args(&long).is_ok());
        for (arguments, error) in [
            (r#"{}"#, "command is missing: give shell code as one string"),
            (
                r#"{"cwd":"."}"#,
                r#"unknown argument "cwd"; the arguments are ["command", "description", "timeout_s"]"#,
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
                r#"{"command":"ls","timeout_s":"60s"}"#,
                r#"timeout_s must be a whole number from 1 to 1800, not "60s""#,
            ),
            (
                r#"{"command":"ls","timeout_s":0}"#,
                "timeout_s must be a whole number from 1 to 1800, not 0",
            ),
            (
                r#"{"command":"ls","timeout_s":1801}"#,
                "timeout_s must be a whole number from 1 to 1800, not 1801",
            ),
            (
                r#"{"command":"ls","dir":"."}"#,
                r#"unknown argument "dir"; the arguments are ["command", "description", "timeout_s"]"#,
            ),
        ] {
            assert_eq!(args(arguments).unwrap_err(), error, "{arguments}");
        }
        let long = format!(r#"{{"command":"{}"}}"#, "a".repeat(COMMAND_LIMIT + 1));
        assert!(args(&long).is_err());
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
            r#"unknown argument "cwd"; the arguments are ["command", "description", "timeout_s", "view"]"#
        );
        assert_eq!(
            args(r#"{"command":"cat a.png","view":true}"#, false).unwrap_err(),
            r#"unknown argument "view"; the arguments are ["command", "description", "timeout_s"]"#
        );
        let schema = shell_schema(60, false, &[Kind::Jpeg, Kind::Webp]);
        let view = schema["parameters"]["properties"]["view"]["description"]
            .as_str()
            .unwrap();
        assert!(view.contains("one JPEG or WebP file to stdout, such as `cat chart.jpg`"));
        assert!(view.contains("`magick photo.heic jpg:-`"));
        assert!(view.contains("pixels") && !view.contains("PDF"));
        let schema = shell_schema(60, false, &[Kind::Pdf, Kind::Png]);
        let view = schema["parameters"]["properties"]["view"]["description"].to_string();
        assert!(view.contains("one PDF or PNG file to stdout, such as `cat chart.png`"));
        assert!(view.contains("its pages") && view.contains("pixels"));
        let text = shell_schema(60, false, &[]).to_string();
        assert!(!text.contains("view") && !text.contains("PNG"), "{text}");
    }
    #[test]
    fn the_schema_asks_for_descriptions_only_when_they_are_shown() {
        let described = shell_schema(60, true, &[]);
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
        let literal = shell_schema(60, false, &[]);
        let parameters = &literal["parameters"];
        assert_eq!(parameters["required"], json!(["command"]));
        assert!(parameters["properties"].get("description").is_none());
        let text = literal["description"].as_str().unwrap();
        assert!(!text.contains("description"), "{text}");
        assert!(text.contains("The user sees each command"), "{text}");
    }

    #[test]
    fn the_schema_asks_for_separate_calls_rather_than_one_long_command() {
        for described in [true, false] {
            let text = shell_schema(60, described, &[])["description"]
                .as_str()
                .unwrap()
                .to_owned();
            // Many calls in one reply, each seen on its own.
            assert!(text.contains("as many calls in one reply"), "{text}");
            assert!(text.contains("at most 16"), "{text}");
            assert!(text.contains("the user sees each one on its own"), "{text}");
            // Split into one call per step; never merge with && or ;.
            assert!(
                text.contains("never merge several into one long command"),
                "{text}"
            );
            assert!(text.contains("far easier for the user"), "{text}");
            // A real dependency still chains inside one call.
            assert!(text.contains("chained with &&"), "{text}");
            // The model must never learn that a call needed or met approval.
            assert!(!text.contains("approv"), "{text}");
        }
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
