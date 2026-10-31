//! The provider protocols' values: which wire a profile speaks, the seal an
//! edited reply keeps, how a backend wants a reply's reasoning named back, how
//! long Claude keeps a cached prefix, and the reasoning effort it takes. The
//! request bodies, the stream decoding, and the prefix hash are the host's.
//!
//! It also holds what a record and a live line look like on the wire
//! (`Recorded`, `redact`): a table of what a view is told, not the log with
//! some fields hidden. What stays behind is the provider's seal, reasoning
//! text, the frame's instructions and tools, the trace, a failure's own
//! detail and place, and the rule number that decided a call.
use crate::{
    authority::Failure as AuthorityFailure,
    conversation::{Call, Message, Prompt, Replay, Role, ToolResult},
    live::Chunk,
    live::Kind as Live,
    media::Media,
    policy::{Action, Approval},
    record::{Attempt, McpRecord, Outcome, PolicyRecord, Record, Settings, Warm},
    usage::{Speed, Usage},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    #[default]
    ChatCompletions,
    OpenaiResponses,
    AnthropicMessages,
}
impl Wire {
    /// Every wire, in the order a picker offers them.
    pub const ALL: [Self; 3] = [
        Self::ChatCompletions,
        Self::OpenaiResponses,
        Self::AnthropicMessages,
    ];
    /// Efforts the wire takes: Claude has no `none` or `minimal`.
    pub fn efforts(self) -> &'static [Effort] {
        match self {
            Self::AnthropicMessages => &Effort::ANTHROPIC,
            _ => &Effort::ALL,
        }
    }
    /// The seal an edited reply keeps: its reasoning items, which go back
    /// while the reasoning still says what they do. Chat keeps none.
    pub fn edited(self, replay: &Replay) -> Option<Replay> {
        match self {
            Self::ChatCompletions => None,
            Self::OpenaiResponses => {
                let output = (replay.output.iter()).filter(|item| item["type"] == "reasoning");
                kept(replay, output.cloned().collect(), None)
            }
            Self::AnthropicMessages => {
                let output = (replay.output.iter()).take_while(|block| thinking(block));
                kept(replay, output.cloned().collect(), replay.prefix.clone())
            }
        }
    }
}
/// What an edited reply keeps of `replay`: `output`, its reasoning, after
/// `prefix`; none when that is empty.
fn kept(replay: &Replay, output: Vec<Value>, prefix: Option<String>) -> Option<Replay> {
    (!output.is_empty()).then(|| Replay {
        output,
        endpoint: replay.endpoint.clone(),
        wire: replay.wire,
        model: replay.model.clone(),
        prefix,
    })
}
/// A Claude content block that is thinking, whole or redacted.
pub fn thinking(block: &Value) -> bool {
    matches!(
        block["type"].as_str(),
        Some("thinking" | "redacted_thinking")
    )
}

/// The name a backend reads a replayed reply's reasoning under. On the chat
/// wire, most take `reasoning`; a gateway whose thinking mode checks every
/// assistant message takes `reasoning_content`, present even when the reply
/// had no reasoning text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reasoning {
    #[default]
    Text,
    Content,
}
impl Reasoning {
    /// The request field the reasoning goes in.
    pub fn field(self) -> &'static str {
        match self {
            Self::Text => "reasoning",
            Self::Content => "reasoning_content",
        }
    }
}

/// How long Claude keeps a cached prefix.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[default]
    #[serde(rename = "1h")]
    OneHour,
}

/// Reasoning effort sent to the provider. `Default` is explicit: the parameter
/// is omitted, which is also what an absent profile default means. `Disabled`
/// is the wire's explicit `none`; models with mandatory reasoning reject it.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "none")]
    Disabled,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}
impl Effort {
    /// The OpenAI-compatible vocabulary, in picker order.
    pub const ALL: [Self; 8] = [
        Self::Default,
        Self::Disabled,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];
    /// Claude's vocabulary, in picker order.
    pub const ANTHROPIC: [Self; 6] = [
        Self::Default,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];
    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|effort| effort.label() == value)
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Disabled => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
    pub fn wire(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            other => Some(other.label()),
        }
    }
}

/// One log record as the wire carries it: an explicit subset, never the log.
///
/// | record | what crosses |
/// |---|---|
/// | `Message` | role, content, calls, the call it answers, result, files |
/// | `Policy` | the call, its command or MCP request, decision, approval |
/// | `Edit` | the length it rewinds the history to |
/// | `Settings` | name, profile, effort |
/// | `Started` | when the turn began |
/// | `Attempt` | the counts, the speeds, the retry, the unsent replies |
/// | `Warm` | time, phase, source boundary, redacted exchange metadata |
/// | `Done` | outcome, error name, one-line detail, timings |
/// | `Child` | the child's name |
///
/// A `Frame` names the endpoint, the instructions, and the tools; a `Trace`
/// names the build, the host's limits, and where a child's prompt came from.
/// Both stay in the authority, and so do a message's `provider_state` and
/// reasoning text, an attempt's failure `detail` and `at`, a done record's
/// `at`, and the hash of the request body.
///
/// `Started` stands past the table on purpose: a turn in flight shows from the
/// `Started` it left, and the record holds one wall-clock number.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Recorded {
    Message {
        message: RecordedMessage,
    },
    Policy(RecordedPolicy),
    /// The history as the user rewrote it, as the length it rewinds to. The
    /// messages themselves never cross; a view that must show the rewritten
    /// tail resets and reads it again.
    Edit {
        rewound: usize,
    },
    Settings(RecordedSettings),
    /// A turn begins, at a wall-clock time.
    Started {
        at_ms: u64,
    },
    Attempt(RecordedAttempt),
    Warm(Warm),
    /// An `agent` call sends the child `name`, which is the child's identity.
    Child {
        name: String,
    },
    Done(Done),
}
impl Recorded {
    /// The wire form of `record`, or `None` when the record stays in the
    /// authority: a `Frame` and a `Trace` carry what no view may see.
    pub fn from_record(record: &Record) -> Option<Self> {
        Some(match record {
            Record::Message { message } => Self::Message {
                message: message.into(),
            },
            Record::Policy(policy) => Self::Policy(policy.into()),
            Record::Edit { messages } => Self::Edit {
                rewound: messages.len(),
            },
            Record::Settings(settings) => Self::Settings(settings.into()),
            Record::Started { at_ms } => Self::Started { at_ms: *at_ms },
            Record::Attempt(attempt) => Self::Attempt(attempt.into()),
            Record::Warm(warm) => {
                let mut warm = warm.clone();
                warm.exchange.detail = None;
                warm.exchange.at = None;
                warm.exchange.body_sha256.clear();
                Self::Warm(warm)
            }
            // The profile a child keeps is in the child's own log.
            Record::Child { name, .. } => Self::Child { name: name.clone() },
            // The record above is a `Done`, which `Done::of_record` takes.
            Record::Done { .. } => Self::Done(Done::of_record(record)?),
            Record::Frame(_) | Record::Trace(_) => return None,
        })
    }
}

/// A message as the wire carries it: what the view draws and what the model
/// said, without the seal the provider checks its cached prefix against.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedMessage {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<Call>,
    /// The call a tool message answers, so a view pairs the two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResult>,
    /// A user message the harness sent from the config, not one typed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Media>,
}
impl From<&Message> for RecordedMessage {
    fn from(message: &Message) -> Self {
        Self {
            role: message.role,
            content: message.content.clone(),
            tool_calls: message.tool_calls.clone(),
            tool_call_id: message.tool_call_id.clone(),
            result: message.result.clone(),
            prompt: message.prompt,
            files: message.files.clone(),
        }
    }
}

/// A policy decision as the wire carries it: the call it decided, what the
/// call asked (bounded as the record bounds it), which rule decided, and the
/// answer. The rule's number and the profile of a child it names stay in the
/// log.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedPolicy {
    pub tool_call_id: String,
    /// A shell call's command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// An `mcp` call's server, tool, and arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpRecord>,
    pub decision: Option<Action>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub approval: Option<Approval>,
}
impl From<&PolicyRecord> for RecordedPolicy {
    fn from(policy: &PolicyRecord) -> Self {
        Self {
            tool_call_id: policy.tool_call_id.clone(),
            command: policy.command.clone(),
            mcp: policy.mcp.clone(),
            decision: policy.decision,
            why: policy.why.clone(),
            approval: policy.approval,
        }
    }
}

/// What `/name`, `/profile`, or `/effort` set. The launcher its commands run
/// through stays in the authority: it is a program and its arguments, not
/// something a view shows.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedSettings {
    pub name: Option<String>,
    pub profile: String,
    pub effort: Option<Effort>,
}
impl From<&Settings> for RecordedSettings {
    fn from(settings: &Settings) -> Self {
        Self {
            name: settings.name.clone(),
            profile: settings.profile.clone(),
            effort: settings.effort,
        }
    }
}

/// One HTTP exchange as the wire carries it: its own numbers, its token counts
/// and speeds, the retry that follows it, and the replies whose thinking did
/// not go back. The failure's `detail` and `at` and the request body's hash
/// stay in the authority.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedAttempt {
    pub attempt: u32,
    pub http_status: u16,
    pub error: Option<String>,
    pub bytes: usize,
    pub ms: u64,
    pub retry_ms: Option<u64>,
    pub output_ms: Option<[u64; 2]>,
    pub answer_ms: Option<[u64; 2]>,
    pub usage: Option<Usage>,
    pub timings: Option<Speed>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unsent_thinking: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd_estimate: Option<f64>,
}
impl From<&Attempt> for RecordedAttempt {
    fn from(attempt: &Attempt) -> Self {
        Self {
            attempt: attempt.attempt,
            http_status: attempt.http_status,
            error: attempt.error.clone(),
            bytes: attempt.bytes,
            ms: attempt.ms,
            retry_ms: attempt.retry_ms,
            output_ms: attempt.output_ms,
            answer_ms: attempt.answer_ms,
            usage: attempt.usage,
            timings: attempt.timings,
            unsent_thinking: attempt.unsent_thinking,
            cost_usd_estimate: attempt.cost_usd_estimate,
        }
    }
}
fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// A turn's end as the wire carries it: what it reported, in one line, and how
/// long it took. Where in lh the error was made stays with the error itself.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Done {
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Total invocation duration, including preflight, in milliseconds.
    pub ms: u64,
    /// Actual wall-clock completion time in Unix milliseconds; tracing only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
}
impl Done {
    /// The fields of a `done` record, or `None` for any other record.
    pub fn of_record(record: &Record) -> Option<Self> {
        let Record::Done {
            outcome,
            error,
            detail,
            ms,
            at_ms,
            ..
        } = record
        else {
            return None;
        };
        Some(Self {
            outcome: *outcome,
            error: error.clone(),
            detail: detail.clone(),
            ms: *ms,
            at_ms: *at_ms,
        })
    }
}

/// A run that ended, when the log's own `Done` cannot say it, as the wire
/// carries it: the run, its outcome or the error's name, and the `Done` the
/// turn built. The record behind it and the local diagnostic, with its pretty
/// facts and reopen path, stay native.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Failed {
    pub run: u64,
    pub recorded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<Done>,
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
}
impl Failed {
    /// What a view is told of the run that ended: its outcome, the error's
    /// name, and the `Done` the turn built, when the log holds none.
    pub fn of(failure: &AuthorityFailure) -> Self {
        Self {
            run: failure.run,
            recorded: failure.recorded,
            done: failure.done.as_ref().and_then(Done::of_record),
            outcome: failure.outcome,
            error: failure.error.clone(),
        }
    }
}

/// One live line as the wire carries it. Reasoning text never crosses: the
/// transcript shows no thinking, so the delta keeps only its presence, which
/// is what the activity word reads. Every other line arrives as the authority
/// wrote it.
pub fn redact(live: &Live) -> Live {
    match live {
        Live::State { name } => Live::State { name: *name },
        Live::Delta {
            kind,
            content,
            elapsed_ms,
        } => Live::Delta {
            kind: *kind,
            content: match kind {
                Chunk::Text => content.clone(),
                Chunk::Reasoning => String::new(),
            },
            elapsed_ms: *elapsed_ms,
        },
        Live::Note { content, level } => Live::Note {
            content: content.clone(),
            level: *level,
        },
        Live::Compacted { removed, failure } => Live::Compacted {
            removed: *removed,
            failure: failure.clone(),
        },
        Live::Approval {
            id,
            tool_call_id,
            call,
            why,
            child,
        } => Live::Approval {
            id: *id,
            tool_call_id: tool_call_id.clone(),
            call: call.clone(),
            why: why.clone(),
            child: child.clone(),
        },
        Live::Resolved { id } => Live::Resolved { id: *id },
        Live::Returned { sequence, text } => Live::Returned {
            sequence: *sequence,
            text: text.clone(),
        },
        Live::TurnEnd {
            disposition,
            done_at,
        } => Live::TurnEnd {
            disposition: *disposition,
            done_at: *done_at,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A sealed reply of `wire` holding `output`, with `reasoning` as its text.
    fn replay(wire: Wire, output: Vec<Value>, reasoning: &str, prefix: Option<&str>) -> Replay {
        let mut message = crate::conversation::Message::text(
            crate::conversation::Role::Assistant,
            "answer".into(),
        );
        message.reasoning = Some(reasoning.into());
        let mut replay = Replay::new(wire, output);
        replay.endpoint = "https://a".into();
        replay.model = "m".into();
        replay.prefix = prefix.map(Into::into);
        replay
    }

    #[test]
    fn an_effort_names_itself_leads_with_the_default_and_parses_its_own_labels() {
        assert_eq!(Effort::ALL.len(), 8);
        assert_eq!(Effort::ANTHROPIC.len(), 6);
        // No `Default` impl: an absent effort is omitted, not sent.
        // Only Claude's vocabulary leaves out `none` and `minimal`.
        assert!(!Effort::ANTHROPIC.contains(&Effort::Disabled));
        for effort in Effort::ALL {
            assert_eq!(Effort::parse(effort.label()), Some(effort));
        }
        assert_eq!(Effort::parse("xhigh"), Some(Effort::XHigh));
        assert_eq!(Effort::parse("XHigh"), None);
        assert_eq!(Effort::parse(""), None);
        // `default` sends nothing; every other effort sends its own label.
        assert_eq!(Effort::Default.wire(), None);
        assert_eq!(Effort::Disabled.wire(), Some("none"));
        assert_eq!(Effort::Max.wire(), Some("max"));
        assert_eq!(Wire::AnthropicMessages.efforts(), &Effort::ANTHROPIC);
        assert_eq!(Wire::ChatCompletions.efforts(), &Effort::ALL);
    }

    #[test]
    fn the_written_names_are_the_ones_providers_and_profiles_use() {
        let effort = |effort: Effort| serde_json::to_string(&effort).unwrap();
        assert_eq!(effort(Effort::Disabled), "\"none\"");
        assert_eq!(effort(Effort::Default), "\"default\"");
        assert_eq!(effort(Effort::XHigh), "\"xhigh\"");
        assert_eq!(effort(Effort::Minimal), "\"minimal\"");
        assert_eq!(
            serde_json::from_str::<Effort>("\"xhigh\"").unwrap(),
            Effort::XHigh
        );
        assert_eq!(
            serde_json::to_string(&CacheTtl::FiveMinutes).unwrap(),
            "\"5m\""
        );
        assert_eq!(serde_json::to_string(&CacheTtl::OneHour).unwrap(), "\"1h\"");
        assert_eq!(CacheTtl::default(), CacheTtl::OneHour);
        assert_eq!(
            serde_json::from_str::<CacheTtl>("\"5m\"").unwrap(),
            CacheTtl::FiveMinutes
        );
        let wire = |wire: Wire| serde_json::to_string(&wire).unwrap();
        assert_eq!(wire(Wire::ChatCompletions), "\"chat_completions\"");
        assert_eq!(wire(Wire::OpenaiResponses), "\"openai_responses\"");
        assert_eq!(wire(Wire::AnthropicMessages), "\"anthropic_messages\"");
        assert_eq!(Wire::default(), Wire::ChatCompletions);
    }

    #[test]
    fn a_replys_reasoning_goes_in_the_field_its_backend_reads() {
        assert_eq!(Reasoning::default(), Reasoning::Text);
        assert_eq!(Reasoning::Text.field(), "reasoning");
        assert_eq!(Reasoning::Content.field(), "reasoning_content");
    }

    #[test]
    fn an_edit_keeps_the_reasoning_items_that_still_say_what_they_did() {
        // Chat keeps none.
        assert_eq!(
            Wire::ChatCompletions.edited(&replay(Wire::ChatCompletions, vec![], "t", None)),
            None
        );
        // Responses keeps its reasoning items, and nothing else.
        let items = vec![
            json!({"type":"reasoning","id":"r","summary":[{"type":"summary_text","text":"t"}],"encrypted_content":"opaque-synthetic"}),
            json!({"type":"message","id":"m","role":"assistant","content":[{"type":"output_text","text":"answer"}]}),
        ];
        let kept = Wire::OpenaiResponses
            .edited(&replay(Wire::OpenaiResponses, items, "t", Some("p")))
            .unwrap();
        assert_eq!(kept.output.len(), 1);
        assert_eq!(kept.output[0]["type"], "reasoning");
        assert_eq!(
            (kept.endpoint.as_str(), kept.model.as_str()),
            ("https://a", "m")
        );
        // Responses keeps no prefix: the seal is checked against the text.
        assert_eq!(kept.prefix, None);
        // Nothing is kept when the items are not reasoning: no seal at all.
        let text = vec![json!({"type":"message","id":"m"})];
        assert_eq!(
            Wire::OpenaiResponses.edited(&replay(Wire::OpenaiResponses, text, "t", None)),
            None
        );
        // Claude keeps the thinking blocks that lead its output, and with
        // them the prefix they went after.
        let blocks = vec![
            json!({"type":"thinking","thinking":"thought-synthetic","signature":"sig-synthetic"}),
            json!({"type":"redacted_thinking","data":"redacted-synthetic"}),
            json!({"type":"text","text":"answer"}),
        ];
        let kept = Wire::AnthropicMessages
            .edited(&replay(Wire::AnthropicMessages, blocks, "t", Some("p")))
            .unwrap();
        assert_eq!(kept.output.len(), 2);
        assert_eq!(kept.prefix.as_deref(), Some("p"));
        // Thinking after the answer is not the reply's seal.
        let late = vec![
            json!({"type":"text","text":"answer"}),
            json!({"type":"thinking","thinking":"thought-synthetic","signature":"sig-synthetic"}),
        ];
        assert_eq!(
            Wire::AnthropicMessages.edited(&replay(Wire::AnthropicMessages, late, "t", None)),
            None
        );
    }
}

/// The wire's promises, as tests: what crosses, what never does, and the tags a
/// second front end decodes.
#[cfg(test)]
mod recorded_tests {
    use super::*;
    use crate::{
        authority::Diagnostic,
        conversation::{Skip, Status, ToolResult},
        event::AuthorityEvent,
        json::Int,
        live::Level,
        live::{Disposition, Phase},
        media::Kind as MediaKind,
        record::{Entry, Failure, Frame},
        trace::{Build, Origin, Trace},
    };
    use serde_json::json;

    const SECRET: &str = "synthetic-secret-0123456789";

    /// A reply with everything the wire must drop: the provider's seal, the
    /// prefix it was checked against, and the readable reasoning.
    fn sealed() -> Message {
        let mut message = Message::text(Role::Assistant, "answer".into());
        message.tool_calls = vec![Call::shell("call-1".into(), "{\"command\":\"ls\"}".into())];
        message.reasoning = Some(SECRET.into());
        message.provider_state = Some(Replay {
            output: vec![json!({"type": "reasoning", "encrypted_content": SECRET})],
            endpoint: "https://provider.invalid".into(),
            wire: Wire::OpenaiResponses,
            model: "m".into(),
            prefix: Some(SECRET.into()),
        });
        message
    }
    fn usage() -> Usage {
        Usage {
            prompt_tokens: 11,
            completion_tokens: 3,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: None,
            cost_usd: None,
        }
    }
    /// An exchange whose failure detail, place, and body hash are all secret.
    fn attempt() -> Attempt {
        Attempt {
            attempt: 1,
            http_status: 200,
            error: None,
            detail: Some(SECRET.into()),
            at: Some(SECRET.into()),
            bytes: 12,
            ms: 34,
            retry_ms: Some(500),
            output_ms: Some([0, 10]),
            answer_ms: Some([2, 9]),
            usage: Some(usage()),
            timings: None,
            body_sha256: "0123456789abcdef".into(),
            unsent_thinking: 3,
            cost_usd_estimate: Some(0.5),
        }
    }
    /// A traced turn: the build, the limits, and where a child came from, which
    /// carries the secret here.
    fn trace() -> Trace {
        Trace {
            build: Build {
                version: "0.0.0".into(),
                revision: None,
                dirty: None,
            },
            cost: None,
            retry_max: Int(4),
            idle_timeout_s: Int(120),
            command_timeout_s: Int(120),
            command_output_bytes: Int(65536),
            max_running_agents: Int(4),
            compact_threshold: None,
            origin: Some(Origin {
                turn: 0,
                tool_call_id: SECRET.into(),
                parent_bytes: 1,
            }),
        }
    }
    /// A frame whose instructions and tools both hold the secret.
    fn frame() -> Frame {
        Frame {
            endpoint: "https://provider.invalid/v1".into(),
            wire: Wire::ChatCompletions,
            model: "m".into(),
            effort: None,
            max_tokens: Some(1024),
            instructions: format!("you are {SECRET}"),
            tools: vec![json!({"name": SECRET, "description": SECRET})],
            extra_body: None,
            cache_ttl: None,
        }
    }
    /// Every variant of `Record`, so the table is checked against the log and
    /// not against whatever a test happened to build.
    fn records() -> Vec<Record> {
        vec![
            Record::Message { message: sealed() },
            Record::Policy(PolicyRecord {
                tool_call_id: "call-1".into(),
                command: Some("ls".into()),
                mcp: None,
                agent: None,
                decision: Some(Action::Allow),
                rule: Some(1),
                why: None,
                approval: None,
            }),
            Record::Edit {
                messages: vec![
                    Entry::New(Box::new(Message::text(Role::User, SECRET.into()))),
                    Entry::Keep(0),
                ],
            },
            Record::Frame(frame()),
            Record::Settings(Settings {
                name: Some("own".into()),
                profile: "work".into(),
                effort: Some(Effort::Low),
                environment: None,
            }),
            Record::Started { at_ms: 7 },
            Record::Attempt(attempt()),
            Record::Trace(trace()),
            Record::Child {
                name: "kid".into(),
                profile: SECRET.into(),
            },
            Record::Done {
                outcome: None,
                error: Some("RemoteTurnFailed".into()),
                detail: Some("boom".into()),
                at: Some(SECRET.into()),
                ms: 99,
                at_ms: Some(1000),
            },
            Record::Warm(Warm {
                at_ms: 1001,
                phase: crate::warming::Phase::Idle,
                source: 99,
                exchange: attempt(),
            }),
        ]
    }

    #[test]
    fn every_record_has_a_wire_form_or_stays_in_the_authority() {
        let mapped: Vec<Option<Recorded>> = records().iter().map(Recorded::from_record).collect();
        assert_eq!(mapped.len(), 11);
        assert!(matches!(mapped[0], Some(Recorded::Message { .. })));
        assert!(matches!(mapped[1], Some(Recorded::Policy(_))));
        assert!(matches!(mapped[2], Some(Recorded::Edit { rewound: 2 })));
        assert!(
            mapped[3].is_none(),
            "the frame names the endpoint and tools"
        );
        assert!(matches!(mapped[4], Some(Recorded::Settings(_))));
        assert!(matches!(mapped[5], Some(Recorded::Started { at_ms: 7 })));
        assert!(matches!(mapped[6], Some(Recorded::Attempt(_))));
        assert!(mapped[7].is_none(), "the trace names the build and origin");
        assert!(matches!(mapped[8], Some(Recorded::Child { .. })));
        assert!(matches!(mapped[9], Some(Recorded::Done(_))));
        assert!(matches!(mapped[10], Some(Recorded::Warm(_))));
        assert_eq!(
            mapped.iter().filter(|recorded| recorded.is_some()).count(),
            9
        );
    }

    #[test]
    fn no_secret_crosses_in_a_record_or_in_the_event_that_carries_it() {
        let (mut wire, mut events) = (String::new(), String::new());
        for record in records() {
            let Some(recorded) = Recorded::from_record(&record) else {
                continue;
            };
            wire.push_str(&serde_json::to_string(&recorded).unwrap());
            let event = AuthorityEvent::Recorded {
                at: 1,
                record: recorded,
            };
            events.push_str(&serde_json::to_string(&event).unwrap());
        }
        for name in [
            SECRET,
            "provider_state",
            "body_sha256",
            "instructions",
            "diagnostic",
            "\"at\":",
        ] {
            assert!(!wire.contains(name), "{name} reached the wire");
        }
        // The event adds the log offset it was read at, and nothing else.
        assert!(events.contains("\"at\":1"));
        assert!(!events.contains(SECRET));
        assert!(!events.contains("provider_state"));
    }

    #[test]
    fn warming_redacts_exchange_secrets_and_round_trips_its_accounting() {
        let record = Record::Warm(Warm {
            at_ms: 1001,
            phase: crate::warming::Phase::Streaming,
            source: 99,
            exchange: attempt(),
        });
        let value = serde_json::to_value(Recorded::from_record(&record).unwrap()).unwrap();
        let exchange = &value["exchange"];
        assert!(exchange.get("detail").is_none());
        assert!(exchange.get("at").is_none());
        assert!(exchange.get("body_sha256").is_none());
        let Recorded::Warm(warm) = serde_json::from_value(value).unwrap() else {
            panic!("expected warm record");
        };
        assert_eq!(warm.at_ms, 1001);
        assert_eq!(warm.source, 99);
        assert_eq!(warm.exchange.usage, Some(usage()));
        assert_eq!(warm.exchange.cost_usd_estimate, Some(0.5));
    }

    #[test]
    fn an_attempt_carries_its_counts_and_no_detail_place_or_body_hash() {
        let recorded = Recorded::from_record(&Record::Attempt(attempt())).unwrap();
        assert_eq!(
            serde_json::to_value(&recorded).unwrap(),
            json!({
                "type": "attempt",
                "attempt": 1,
                "http_status": 200,
                "error": null,
                "bytes": 12,
                "ms": 34,
                "retry_ms": 500,
                "output_ms": [0, 10],
                "answer_ms": [2, 9],
                "usage": {"prompt_tokens": 11, "completion_tokens": 3},
                "timings": null,
                "unsent_thinking": 3,
                "cost_usd_estimate": 0.5,
            })
        );
    }

    #[test]
    fn a_message_carries_the_result_it_answers_and_never_the_seal() {
        let mut tool = Message::text(Role::Tool, "out".into());
        tool.tool_call_id = Some("call-1".into());
        tool.result = Some(ToolResult {
            status: Status::Exited,
            reason: Some(Skip::NotRun),
            exit_code: Some(0),
            signal: None,
            output_bytes: 3,
            elapsed_ms: Some(1),
            artifact: Some("artifact-0123456789abcdef".into()),
            error: None,
        });
        tool.files = vec![Media {
            kind: MediaKind::Png,
            bytes: 3,
            width: 1,
            height: 1,
            sha256: "0011223344556677".into(),
            name: None,
        }];
        let value = serde_json::to_value(
            Recorded::from_record(&Record::Message { message: tool }).unwrap(),
        )
        .unwrap();
        assert_eq!(value["type"], json!("message"));
        assert_eq!(value["message"]["role"], json!("tool"));
        assert_eq!(value["message"]["tool_call_id"], json!("call-1"));
        assert_eq!(value["message"]["result"]["status"], json!("exited"));
        assert_eq!(value["message"]["result"]["reason"], json!("not_run"));
        assert_eq!(value["message"]["files"][0]["type"], json!("image/png"));
        // A sealed reply keeps its text and its calls, and neither the seal
        // nor the reasoning it was built from.
        let value = serde_json::to_value(
            Recorded::from_record(&Record::Message { message: sealed() }).unwrap(),
        )
        .unwrap();
        assert_eq!(value["message"]["content"], json!("answer"));
        assert_eq!(
            value["message"]["tool_calls"][0]["function"]["name"],
            json!("shell")
        );
        assert!(value["message"].get("provider_state").is_none());
        assert!(value["message"].get("reasoning").is_none());
    }

    #[test]
    fn the_bounded_fields_cross_and_the_host_ones_do_not() {
        // A policy keeps the call, its command, the decision, and the answer;
        // the rule that decided and the child profile stay home.
        let policy = PolicyRecord {
            tool_call_id: "call-1".into(),
            command: Some("ls".into()),
            mcp: None,
            agent: Some("kid".into()),
            decision: Some(Action::Ask),
            rule: Some(7),
            why: None,
            approval: Some(Approval::AllowOnce),
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&Record::Policy(policy)).unwrap()).unwrap(),
            json!({
                "type": "policy",
                "tool_call_id": "call-1",
                "command": "ls",
                "decision": "ask",
                "approval": "allow_once",
            })
        );
        // A settings record keeps no launcher: it is a program, not a label.
        let settings = Settings {
            name: Some("own".into()),
            profile: "work".into(),
            effort: Some(Effort::Low),
            environment: Some(crate::argv::Argv::try_from(vec![SECRET.to_owned()]).unwrap()),
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&Record::Settings(settings)).unwrap())
                .unwrap(),
            json!({"type": "settings", "name": "own", "profile": "work", "effort": "low"})
        );
        // An edit is the length it rewinds to, never the messages.
        let edit = Record::Edit {
            messages: vec![
                Entry::New(Box::new(Message::text(Role::User, SECRET.into()))),
                Entry::Keep(0),
            ],
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&edit).unwrap()).unwrap(),
            json!({"type": "edit", "rewound": 2})
        );
        // A child is its name; its profile is in the child's own log.
        let child = Record::Child {
            name: "kid".into(),
            profile: SECRET.into(),
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&child).unwrap()).unwrap(),
            json!({"type": "child", "name": "kid"})
        );
        // A done keeps the one-line detail and no place.
        let done = Record::Done {
            outcome: Some(Outcome::Completed),
            error: None,
            detail: Some("boom".into()),
            at: Some(SECRET.into()),
            ms: 99,
            at_ms: Some(1000),
        };
        assert_eq!(
            serde_json::to_value(Recorded::from_record(&done).unwrap()).unwrap(),
            json!({
                "type": "done",
                "outcome": "completed",
                "error": null,
                "detail": "boom",
                "ms": 99,
                "at_ms": 1000,
            })
        );
    }

    #[test]
    fn a_reasoning_delta_keeps_its_word_and_loses_its_text() {
        let reasoning = Live::Delta {
            kind: Chunk::Reasoning,
            content: SECRET.into(),
            elapsed_ms: Some(5),
        };
        assert_eq!(
            redact(&reasoning),
            Live::Delta {
                kind: Chunk::Reasoning,
                content: String::new(),
                elapsed_ms: Some(5),
            }
        );
        let event = AuthorityEvent::Live {
            at: 1,
            live: redact(&reasoning),
        };
        assert!(!serde_json::to_string(&event).unwrap().contains(SECRET));
        // Every other line crosses as the authority wrote it.
        let lines = [
            Live::State {
                name: Phase::Generating,
            },
            Live::Delta {
                kind: Chunk::Text,
                content: "answer".into(),
                elapsed_ms: None,
            },
            Live::Note {
                content: "dropped".into(),
                level: Level::Warning,
            },
            Live::Compacted {
                removed: 2,
                failure: Failure::default(),
            },
            Live::Approval {
                id: 1,
                tool_call_id: "call-1".into(),
                call: "ls".into(),
                why: "asks".into(),
                child: None,
            },
            Live::Resolved { id: 1 },
            Live::Returned {
                sequence: 3,
                text: "unsent".into(),
            },
            Live::TurnEnd {
                disposition: Disposition::Done,
                done_at: Some(9),
            },
        ];
        for line in &lines {
            assert_eq!(&redact(line), line);
        }
    }

    #[test]
    fn a_failed_run_keeps_its_outcome_and_no_record_or_diagnostic() {
        let failure = AuthorityFailure {
            run: 3,
            recorded: false,
            done: Some(Record::Done {
                outcome: None,
                error: Some("RemoteTurnFailed".into()),
                detail: Some("boom".into()),
                at: Some(SECRET.into()),
                ms: 9,
                at_ms: Some(10),
            }),
            outcome: None,
            error: Some("RemoteTurnFailed".into()),
            diagnostic: Some(Diagnostic {
                report: SECRET.into(),
                files: None,
            }),
        };
        let failed = Failed::of(&failure);
        let bytes = serde_json::to_string(&failed).unwrap();
        assert!(!bytes.contains(SECRET));
        assert!(!bytes.contains("diagnostic"));
        assert_eq!(
            failed.done,
            Some(Done {
                outcome: None,
                error: Some("RemoteTurnFailed".into()),
                detail: Some("boom".into()),
                ms: 9,
                at_ms: Some(10),
            })
        );
        // A record that is not a done names nothing, and a failure the log
        // holds carries no record at all.
        assert_eq!(Done::of_record(&Record::Started { at_ms: 0 }), None);
        let held = AuthorityFailure {
            run: 4,
            recorded: true,
            done: None,
            outcome: Some(Outcome::Completed),
            error: None,
            diagnostic: None,
        };
        assert_eq!(Failed::of(&held).done, None);
    }

    #[test]
    fn the_recorded_tags_are_stable_and_every_record_round_trips() {
        let cases = vec![
            (
                Recorded::Message {
                    message: RecordedMessage::from(&Message::text(Role::User, "hi".into())),
                },
                "message",
            ),
            (
                Recorded::Policy(RecordedPolicy::from(&PolicyRecord {
                    tool_call_id: "call-1".into(),
                    command: None,
                    mcp: Some(McpRecord {
                        server: "s".into(),
                        tool: Some("t".into()),
                        arguments: None,
                    }),
                    agent: None,
                    decision: None,
                    rule: None,
                    why: None,
                    approval: None,
                })),
                "policy",
            ),
            (Recorded::Edit { rewound: 0 }, "edit"),
            (
                Recorded::Settings(RecordedSettings::from(&Settings {
                    name: None,
                    profile: "work".into(),
                    effort: None,
                    environment: None,
                })),
                "settings",
            ),
            (Recorded::Started { at_ms: 0 }, "started"),
            (
                Recorded::Attempt(RecordedAttempt::from(&attempt())),
                "attempt",
            ),
            (Recorded::Child { name: "kid".into() }, "child"),
            (
                Recorded::Done(Done {
                    outcome: Some(Outcome::Completed),
                    error: None,
                    detail: None,
                    ms: 1,
                    at_ms: None,
                }),
                "done",
            ),
        ];
        assert_eq!(cases.len(), 8);
        for (recorded, tag) in cases {
            let value = serde_json::to_value(&recorded).unwrap();
            assert_eq!(value["type"], json!(tag));
            assert_eq!(serde_json::from_value::<Recorded>(value).unwrap(), recorded);
        }
    }
}
