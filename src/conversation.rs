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
    /// Chat wire only: the reasoning trace exactly as streamed and displayed.
    /// Stored with the assistant message and replayed on later requests. The
    /// Responses wire keeps reasoning inside the opaque replay item instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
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
            reasoning: None,
            provider_state: None,
        }
    }
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    /// Cached input tokens read from the provider cache, when the wire reports
    /// them as a breakdown of `prompt_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    /// Input tokens written to an explicit provider cache, when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Provider-reported cost in USD, when the provider accounts for it
    /// (OpenRouter). Never synthesized from local rates.
    #[serde(default, rename = "cost", skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}
impl Usage {
    /// A nonsensical reported cost is discarded, not propagated or guessed.
    /// Cache counts that exceed the prompt total are dropped as inconsistent.
    pub fn sanitize(mut self) -> Self {
        if self
            .cost_usd
            .is_some_and(|cost| !cost.is_finite() || !(0.0..=1_000_000.0).contains(&cost))
        {
            self.cost_usd = None;
        }
        let prompt = self.prompt_tokens;
        if self.cached_tokens.is_some_and(|tokens| tokens > prompt) {
            self.cached_tokens = None;
        }
        if self
            .cache_write_tokens
            .is_some_and(|tokens| tokens > prompt)
        {
            self.cache_write_tokens = None;
        }
        if let (Some(read), Some(write)) = (self.cached_tokens, self.cache_write_tokens)
            && read.saturating_add(write) > prompt
        {
            self.cached_tokens = None;
            self.cache_write_tokens = None;
        }
        self
    }
}
/// Recorded token totals, not a bill. A missing usage record makes cost unknown.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UsageTotal {
    pub prompt: u64,
    pub completion: u64,
    /// Recorded cached-input reads; totals only, never per-response.
    #[serde(default)]
    pub cached: u64,
    /// Recorded explicit cache writes; totals only.
    #[serde(default)]
    pub cache_write: u64,
    pub last: Option<Usage>,
    pub complete: bool,
    /// Sum of provider-reported costs, shown only when every recorded response
    /// reported one (`cost_seen && cost_complete`).
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub cost_seen: bool,
    #[serde(default = "known")]
    pub cost_complete: bool,
}
fn known() -> bool {
    true
}
impl Default for UsageTotal {
    fn default() -> Self {
        Self {
            prompt: 0,
            completion: 0,
            cached: 0,
            cache_write: 0,
            last: None,
            complete: true,
            cost_usd: 0.0,
            cost_seen: false,
            cost_complete: true,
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
                self.cached.checked_add(usage.cached_tokens.unwrap_or(0)),
                self.cache_write
                    .checked_add(usage.cache_write_tokens.unwrap_or(0)),
            ) {
                (Some(prompt), Some(completion), Some(cached), Some(cache_write)) => {
                    self.prompt = prompt;
                    self.completion = completion;
                    self.cached = cached;
                    self.cache_write = cache_write;
                }
                _ => self.complete = false,
            }
            match usage.cost_usd {
                Some(cost) if cost.is_finite() && (0.0..=1_000_000.0).contains(&cost) => {
                    self.cost_usd += cost;
                    self.cost_seen = true;
                }
                _ => self.cost_complete = false,
            }
        } else {
            self.complete = false;
            self.cost_complete = false;
        }
    }
    /// Provider-reported total, only when every recorded response reported cost.
    pub fn provider_cost(&self) -> Option<f64> {
        (self.complete && self.cost_seen && self.cost_complete).then_some(self.cost_usd)
    }
    /// Estimated total from recorded token counts and profile rates. `None`
    /// when usage is incomplete or a reported cache component has no rate, so
    /// a missing price is never silently counted as zero.
    pub fn estimate(&self, cost: &crate::config::Cost) -> Option<f64> {
        if !self.complete {
            return None;
        }
        let cached = self.cached.min(self.prompt);
        let write = self.cache_write.min(self.prompt.saturating_sub(cached));
        let uncached = self.prompt.saturating_sub(cached).saturating_sub(write);
        let mut total = uncached as f64 * cost.input_usd_per_million
            + self.completion as f64 * cost.output_usd_per_million;
        if cached > 0 {
            total += cached as f64 * cost.cache_read_usd_per_million?;
        }
        if write > 0 {
            total += write as f64 * cost.cache_write_usd_per_million?;
        }
        Some(total / 1_000_000.0)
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
        if message
            .reasoning
            .as_ref()
            .is_some_and(|s| s.len() > TEXT_LIMIT)
        {
            return Err(Error::new("ResponseLimit"));
        }
        if message.reasoning.is_some() && message.role != Role::Assistant {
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

    #[test]
    fn cache_tokens_are_sanitized_and_priced_when_rates_exist() {
        use crate::config::Cost;
        let cost = Cost {
            input_usd_per_million: 1.0,
            output_usd_per_million: 2.0,
            cache_read_usd_per_million: Some(0.1),
            cache_write_usd_per_million: Some(1.25),
        };
        let usage = |prompt, completion, cached, write| Usage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: prompt + completion,
            cached_tokens: cached,
            cache_write_tokens: write,
            cost_usd: None,
        };
        let mut total = UsageTotal::default();
        total.add(Some(usage(1000, 100, Some(400), Some(200))));
        // 400 uncached * 1 + 400 read * 0.1 + 200 write * 1.25 + 100 out * 2.
        let expected = (400.0 + 40.0 + 250.0 + 200.0) / 1_000_000.0;
        assert_eq!(total.estimate(&cost), Some(expected));

        // A reported component without a rate makes the estimate unavailable.
        let no_read = Cost {
            cache_read_usd_per_million: None,
            ..cost
        };
        assert_eq!(total.estimate(&no_read), None);

        // Counts that cannot be a breakdown of the prompt are dropped.
        let bad = usage(10, 1, Some(11), Some(1)).sanitize();
        assert_eq!(bad.cached_tokens, None);
        assert_eq!(bad.cache_write_tokens, Some(1));
        let inconsistent = usage(10, 1, Some(6), Some(6)).sanitize();
        assert_eq!(inconsistent.cached_tokens, None);
        assert_eq!(inconsistent.cache_write_tokens, None);
    }
}
