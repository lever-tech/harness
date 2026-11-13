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
    Diagnostic(crate::diagnostic::Diagnostic),
    Message {
        message: RecordedMessage<'static>,
    },
    Policy(RecordedPolicy),
    /// The history as the user rewrote it, as the length it rewinds to. The
    /// messages themselves never cross; a view that must show the rewritten
    /// tail resets and reads it again.
    Edit {
        kind: crate::record::EditKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens: Option<[u64; 2]>,
    },
    Rewind {
        to: u64,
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
            Record::Diagnostic(diagnostic) => Self::Diagnostic(diagnostic.clone()),
            Record::Message { message, .. } => Self::Message {
                message: RecordedMessage::from(message).into_owned(),
            },
            Record::Policy(policy) => Self::Policy(policy.into()),
            Record::Edit { kind, tokens, .. } => Self::Edit {
                kind: *kind,
                tokens: *tokens,
            },
            Record::Rewind { to } => Self::Rewind { to: *to },
            Record::Settings(settings) => Self::Settings(settings.into()),
            Record::Started { at_ms, .. } => Self::Started { at_ms: *at_ms },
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
            Record::Done { .. } => Self::Done(Done::of_record(record)?),
            Record::Frame(_)
            | Record::Trace(_)
            | Record::Accepted { .. }
            | Record::Acked { .. } => return None,
        })
    }
}

/// A message as the wire carries it: what the view draws and what the model
/// said, without the seal the provider checks its cached prefix against.
/// Borrowed while encoding a fragment, so a giant body is not cloned afresh
/// for every 64 KiB fragment; private reasoning and provider state cannot
/// enter it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordedMessage<'a> {
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "empty")]
    pub tool_calls: Cow<'a, [Call]>,
    /// The call a tool message answers, so a view pairs the two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<Cow<'a, str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Cow<'a, ToolResult>>,
    /// A user message the harness sent from the config, not one typed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
    #[serde(default, skip_serializing_if = "empty")]
    pub files: Cow<'a, [Media]>,
}
fn empty<T>(slice: &[T]) -> bool {
    slice.is_empty()
}
impl<'a> From<&'a Message> for RecordedMessage<'a> {
    fn from(message: &'a Message) -> Self {
        Self {
            role: message.role,
            content: message.content.as_deref().map(Cow::Borrowed),
            tool_calls: Cow::Borrowed(&message.tool_calls),
            tool_call_id: message.tool_call_id.as_deref().map(Cow::Borrowed),
            result: message.result.as_ref().map(Cow::Borrowed),
            prompt: message.prompt,
            files: Cow::Borrowed(&message.files),
        }
    }
}
impl RecordedMessage<'_> {
    pub fn into_owned(self) -> RecordedMessage<'static> {
        RecordedMessage {
            role: self.role,
            prompt: self.prompt,
            content: self.content.map(|text| Cow::Owned(text.into_owned())),
            tool_calls: Cow::Owned(self.tool_calls.into_owned()),
            tool_call_id: self.tool_call_id.map(|id| Cow::Owned(id.into_owned())),
            result: self.result.map(|result| Cow::Owned(result.into_owned())),
            files: Cow::Owned(self.files.into_owned()),
        }
    }
}
pub fn message_record(message: &Message) -> impl Serialize + '_ {
    #[derive(Serialize)]
    struct Envelope<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        message: RecordedMessage<'a>,
    }
    Envelope {
        kind: "message",
        message: message.into(),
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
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

/// What `/name`, `/profile`, or `/effort` set. The shell `/shell` sets
/// reaches views in the banner's facts, as one line.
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub summary: bool,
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
            summary: attempt.summary,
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
/// long it took. Where in lh the error was made stays with the error.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Done {
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(flatten)]
    pub timing: crate::status::Timing,
}
impl Done {
    pub fn of_record(record: &Record) -> Option<Self> {
        let Record::Done {
            outcome,
            error,
            detail,
            timing,
            ..
        } = record
        else {
            return None;
        };
        Some(Self {
            outcome: *outcome,
            error: error.clone(),
            detail: detail.clone(),
            timing: timing.clone(),
        })
    }
}
