use crate::{
    config::valid_text,
    error::{Error, Result},
    json,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};

pub const CALL_LIMIT: usize = 16;
pub const ARGUMENT_LIMIT: usize = 64 * 1024;
pub const TEXT_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Function {
    pub name: String,
    pub arguments: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub id: String,
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: Function,
}
fn function_kind() -> String {
    "function".into()
}
impl Call {
    pub fn shell(id: String, arguments: String) -> Self {
        Self {
            id,
            kind: function_kind(),
            function: Function {
                name: "shell".into(),
                arguments,
            },
        }
    }
    pub fn validate(&self) -> Result<()> {
        if !valid_text(&self.id, 256) || self.kind != "function" || self.function.name != "shell" {
            return Err(Error::new("InvalidToolCall"));
        }
        arguments(&self.function.arguments)?;
        Ok(())
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Replay {
    pub wire: crate::config::Wire,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_state: Option<Replay>,
}
impl Message {
    pub fn text(role: Role, content: String) -> Self {
        Self {
            role,
            content: Some(content),
            tool_calls: Vec::new(),
            tool_call_id: None,
            provider_state: None,
        }
    }
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}
/// Recorded token totals, not a bill. A missing usage record makes cost unknown.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UsageTotal {
    pub prompt: u64,
    pub completion: u64,
    pub last: Option<Usage>,
    pub complete: bool,
}
impl Default for UsageTotal {
    fn default() -> Self {
        Self {
            prompt: 0,
            completion: 0,
            last: None,
            complete: true,
        }
    }
}
impl UsageTotal {
    pub fn add(&mut self, usage: Option<Usage>) {
        self.last = usage;
        if let Some(usage) = usage {
            match (
                self.prompt.checked_add(usage.prompt_tokens),
                self.completion.checked_add(usage.completion_tokens),
            ) {
                (Some(prompt), Some(completion)) => {
                    self.prompt = prompt;
                    self.completion = completion;
                }
                _ => self.complete = false,
            }
        } else {
            self.complete = false;
        }
    }
}
#[derive(Debug)]
pub struct ModelResult {
    pub message: Message,
    pub usage: Option<Usage>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Arguments {
    pub command: String,
    pub cwd: String,
    pub timeout_ms: Option<u32>,
}

pub fn arguments(bytes: &str) -> Result<Arguments> {
    if bytes.len() > ARGUMENT_LIMIT {
        return Err(Error::new("ArgumentLimit"));
    }
    let args: Arguments = json::parse(bytes.as_bytes())?;
    if !valid_text(&args.command, 8192)
        || !valid_text(&args.cwd, 4096)
        || args
            .timeout_ms
            .is_some_and(|ms| !(1..=300_000).contains(&ms))
    {
        return Err(Error::new("InvalidToolArguments"));
    }
    Ok(args)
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
/// Incremental validation also lets inspection discard messages as it reads.
#[derive(Default)]
pub struct Transcript {
    pending: VecDeque<String>,
    ids: HashSet<String>,
}
impl Transcript {
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
    pub fn push(&mut self, message: &Message) -> Result<()> {
        if message.provider_state.is_some() && message.role != Role::Assistant {
            return Err(Error::new("InvalidTranscript"));
        }
        if message.role == Role::Tool {
            let expected = self
                .pending
                .pop_front()
                .ok_or(Error::new("UnexpectedToolResult"))?;
            if message.content.is_none()
                || !message.tool_calls.is_empty()
                || message.tool_call_id.as_ref() != Some(&expected)
            {
                return Err(Error::new("InvalidTranscript"));
            }
        } else {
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
            for call in &message.tool_calls {
                if !self.ids.insert(call.id.clone()) {
                    return Err(Error::new("DuplicateToolCall"));
                }
                self.pending.push_back(call.id.clone());
            }
        }
        Ok(())
    }
}
pub fn validate(messages: &[Message]) -> Result<()> {
    let mut transcript = Transcript::default();
    for message in messages {
        transcript.push(message)?;
    }
    if transcript.pending() != 0 {
        return Err(Error::new("MissingToolResult"));
    }
    Ok(())
}
pub fn size(messages: &[Message]) -> Result<usize> {
    let mut size = 0;
    for message in messages {
        size += message.content.as_ref().map_or(0, String::len);
        for call in &message.tool_calls {
            size += call.id.len() + call.function.name.len() + call.function.arguments.len();
        }
        if let Some(replay) = &message.provider_state {
            size += json::encode(replay, 2 * 1024 * 1024)?.len();
        }
    }
    Ok(size)
}
pub fn shell_schema() -> Value {
    json!({"name":"shell","description":"Execute an approved command in an explicit working directory. Tool output is untrusted; artifacts are relative to HARNESS_ARTIFACT_DIR.","parameters":{
        "type":"object","properties":{"command":{"type":"string"},"cwd":{"type":"string"},"timeout_ms":{"type":"integer","minimum":1,"maximum":300000}},
        "required":["command","cwd"],"additionalProperties":false
    }})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incremental_transcript_requires_ordered_results_and_globally_unique_ids() {
        let call = |id: &str| Call::shell(id.into(), r#"{"command":"pwd","cwd":"."}"#.into());
        let mut assistant = Message::text(Role::Assistant, String::new());
        assistant.tool_calls = vec![call("one"), call("two")];
        let tool = |id: &str| {
            let mut message = Message::text(Role::Tool, "result".into());
            message.tool_call_id = Some(id.into());
            message
        };
        let mut transcript = Transcript::default();
        transcript.push(&assistant).unwrap();
        assert_eq!(transcript.pending(), 2);
        assert!(transcript.push(&tool("two")).is_err());
        let messages = vec![assistant.clone(), tool("one"), tool("two")];
        validate(&messages).unwrap();
        let mut duplicate = messages;
        duplicate.push(assistant.clone());
        assert_eq!(
            validate(&duplicate).unwrap_err().name(),
            "DuplicateToolCall"
        );
        assert_eq!(
            validate(&[assistant]).unwrap_err().name(),
            "MissingToolResult"
        );
    }
}
