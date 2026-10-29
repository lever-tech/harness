//! The conversation a log holds, and the records that change it. Every
//! record is checked against the history before it, so a log either loads
//! whole or not at all.
use super::{Header, Trace};
use crate::conversation::{artifact, artifact_index};
use crate::executor::Argv;
use crate::{
    config::endpoint_url,
    conversation::{
        self, AgentAction, CAPTURE_FAILED, CLEANUP_FAILED, Call, McpArguments, Message,
        PROMPT_LIMIT, REASON_LIMIT, Role, SERVER_FAILED, SPAWN_FAILED, Skip, Status, Tool,
        ToolResult, Transcript,
    },
    error::{Error, Result},
    policy::{self, Action, Approval},
    text,
    usage::{Rate, Speed, Usage, UsageTotal},
    wire::{self, CacheTtl, Effort, Wire},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// Messages a web replay keeps in a session's tail. The terminal UI reads a
/// log with `follow_all`, whose tail is the whole log within its byte limit.
pub const REPLAY_LIMIT: usize = 64;
/// A failure's facts in one line, cut to this many bytes.
const DETAIL_LIMIT: usize = 4096;

/// How a completed invocation ended, as recorded in the session log.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    ApprovalRequired,
}

/// One log line after the session record. `--json` prints each one as it is
/// written.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Record {
    Message {
        message: Message,
    },
    Policy(PolicyRecord),
    /// The conversation as the user rewrote it.
    Edit {
        messages: Vec<Entry>,
    },
    /// What the model sees from here on besides the messages.
    Frame(Frame),
    /// What `/name`, `/profile`, or `/effort` changed.
    Settings(Settings),
    /// A turn begins, at a wall-clock time.
    Started {
        at_ms: u64,
    },
    Attempt(Attempt),
    /// Opt-in local metadata; never part of the model-visible conversation.
    Trace(Trace),
    /// An `agent` call sends the child `name`, in `agents/NAME`, a message:
    /// the first starts it with `profile`, which it keeps.
    Child {
        name: String,
        profile: String,
    },
    /// The end of a turn.
    Done {
        outcome: Option<Outcome>,
        error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        at: Option<String>,
        /// Total invocation duration, including preflight, in milliseconds.
        ms: u64,
        /// Actual wall-clock completion time in Unix milliseconds; tracing only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at_ms: Option<u64>,
    },
}
impl Record {
    /// The `done` record of a turn that ended with `result` after `ms`.
    pub fn done(result: &Result<Outcome>, ms: u64) -> Self {
        let Failure { error, detail, at } = Failure::of(result);
        let outcome = result.as_ref().ok().copied();
        Self::Done {
            outcome,
            error,
            detail,
            at,
            ms,
            at_ms: None,
        }
    }
}
/// One message of an edited conversation: the number of a message kept as it
/// was, or a new one.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged)]
pub enum Entry {
    Keep(usize),
    New(Box<Message>),
}
/// The policy decision for one call, written before its result.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRecord {
    pub tool_call_id: String,
    /// A shell call's command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// An `mcp` call's server, tool, and arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpRecord>,
    /// The profile of the child an `agent` call sends a message to: the
    /// text its rules match. Waiting and stopping have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub decision: Option<Action>,
    /// The number from 1 of the policy rule that decided, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<u32>,
    pub approval: Option<Approval>,
}
/// What an `mcp` call asks of which server: a list without a tool, a
/// description without arguments, else a call.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct McpRecord {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Map<String, Value>>,
}
/// What a turn runs with and the request never carries: the session's name,
/// the profile and explicit effort that answer, and the launcher its
/// commands run through once `/environment` changed it from the header's.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub name: Option<String>,
    pub profile: String,
    pub effort: Option<Effort>,
    pub environment: Option<Argv>,
}
impl Settings {
    fn valid(&self) -> bool {
        let applies = self.environment.as_ref().is_none_or(|argv| {
            argv.validate().is_ok() && argv.bytes() <= crate::executor::LAUNCHER_LIMIT
        });
        applies
            && self.name.as_deref().is_none_or(text::valid_label)
            && text::valid_label(&self.profile)
    }
}
/// Where requests go, how, and everything they carry besides the messages,
/// as the profile gave it when the frame was written: requests use the
/// newest frame, never the configuration as it is now, so an edit to the
/// file cannot break the cached prefix. Tools are as lh builds them, before
/// any wire's form.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub endpoint: String,
    pub wire: Wire,
    pub model: String,
    pub effort: Option<Effort>,
    pub max_tokens: Option<u32>,
    /// The system message.
    pub instructions: String,
    pub tools: Vec<Value>,
    pub extra_body: Option<Map<String, Value>>,
    pub cache_ttl: Option<CacheTtl>,
}
impl Frame {
    fn valid(&self) -> bool {
        let named = |tool: &Value| tool.get("name").is_some_and(Value::is_string);
        endpoint_url(&self.endpoint).is_ok()
            && text::valid(&self.model, 256)
            && self.instructions.len() <= PROMPT_LIMIT
            && self.max_tokens != Some(0)
            && self.tools.iter().all(named)
    }
    /// The system message it makes.
    pub fn system(&self) -> Message {
        Message::text(Role::System, self.instructions.trim_end().to_owned())
    }
    /// The tool named `name`, if it offers one.
    pub fn tool(&self, name: &str) -> Option<&Value> {
        (self.tools.iter()).find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
    }
}
/// One HTTP exchange with the model, as raw facts: never content, a key, or
/// a header. `retry_ms` is set when another attempt follows. `output_ms` is
/// when the stream's output first and last grew, since the attempt began, and
/// `answer_ms` the same for the answer alone. `body_sha256` is a short hash
/// of the request body: two requests that share a prefix share it, so a
/// cache hit or a prefix break is auditable.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    pub attempt: u32,
    pub http_status: u16,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    pub bytes: usize,
    pub ms: u64,
    pub retry_ms: Option<u64>,
    pub output_ms: Option<[u64; 2]>,
    pub answer_ms: Option<[u64; 2]>,
    pub usage: Option<Usage>,
    /// The server's own timing, from llama.cpp.
    pub timings: Option<Speed>,
    pub body_sha256: String,
    /// Replies whose thinking the body left out: their provider state did
    /// not go, or history before them changed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unsent_thinking: usize,
    /// The cost at the rates of the profile in use, when the provider
    /// reported none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd_estimate: Option<f64>,
}
fn is_zero(count: &usize) -> bool {
    *count == 0
}
impl Attempt {
    /// Validate canonical attempt metadata, as session readers and writers do.
    pub fn valid(&self) -> bool {
        let span = |span: Option<[u64; 2]>| span.is_none_or(|[first, last]| first <= last);
        let server = |rate: Option<Rate>| rate.is_none_or(|rate| !rate.measured);
        let timings = self
            .timings
            .is_none_or(|t| server(t.encode) && server(t.decode));
        let ok = self.error.is_none();
        valid_failure(&self.error, &self.detail, &self.at)
            && self.attempt > 0
            && span(self.output_ms)
            && span(self.answer_ms)
            && timings
            && (ok || (self.usage.is_none() && self.timings.is_none()))
            && (self.cost_usd_estimate).is_none_or(|cost| cost.is_finite() && cost >= 0.0)
            && self.body_sha256.len() == 16
            && self.body_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    }
    /// The server's timing, else decode measured from the stream. Reasoning
    /// counted apart may be hidden, generated before the answer streams, so
    /// then only the answer and its tokens are timed. A span under a second is
    /// a burst, not a measurement, and yields no rate.
    pub fn speed(&self) -> Speed {
        let server = self.timings.unwrap_or_default();
        let measured = self.usage.and_then(|usage| {
            let (tokens, [first, last]) = match usage.reasoning_tokens {
                Some(reasoning) => (
                    usage.completion_tokens.saturating_sub(reasoning),
                    self.answer_ms?,
                ),
                None => (usage.completion_tokens, self.output_ms?),
            };
            // The first token arrives as the timing starts.
            Rate::measured(tokens.saturating_sub(1), last - first)
        });
        Speed {
            decode: server.decode.or(measured),
            ..server
        }
    }
    /// How long the attempt reasoned before its answer began, when the
    /// provider counted reasoning and timed both spans. Thinking that took
    /// under a second is a burst, not a section of a turn, and yields none.
    pub fn thinking(&self) -> Option<u64> {
        self.usage?.reasoning_tokens.filter(|count| *count > 0)?;
        let [output, _] = self.output_ms?;
        let [answer, _] = self.answer_ms?;
        answer.checked_sub(output).filter(|ms| *ms >= 1_000)
    }
    /// What it adds to `total`: a reply's tokens and speed; or, for one that
    /// failed after output began, tokens spent but never counted.
    pub fn count(&self, total: &mut UsageTotal) {
        if self.error.is_none() {
            total.add(self.usage, self.cost_usd_estimate);
            total.timed(self.speed());
        } else if self.output_ms.is_some() {
            total.add(None, None);
        }
    }
}
/// How a record or event names a failure: `error`, the name scripts match;
/// then `detail`, its facts in one line, when it has any, and `at`, where in
/// lh it was made.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Failure {
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}
impl Failure {
    pub fn of<T>(result: &Result<T>) -> Self {
        let Err(error) = result else {
            return Self::default();
        };
        let detail = error.to_string();
        Self {
            error: Some(error.name().into()),
            detail: (!error.facts().is_empty()).then(|| text::prefix(&detail, DETAIL_LIMIT).into()),
            at: Some(error.location().to_string()),
        }
    }
}
fn valid_failure(error: &Option<String>, detail: &Option<String>, at: &Option<String>) -> bool {
    match error {
        None => detail.is_none() && at.is_none(),
        Some(error) => {
            text::valid(error, 64)
                && error.bytes().all(|b| b.is_ascii_alphanumeric())
                && detail
                    .as_deref()
                    .is_none_or(|d| text::valid(d, DETAIL_LIMIT))
                && at.as_deref().is_none_or(|at| text::valid(at, 256))
        }
    }
}

/// The conversation a log holds: its records applied in order.
#[derive(Default)]
pub struct History {
    pub(super) header: Option<Header>,
    pub messages: Vec<Message>,
    /// Pending calls mean the process stopped mid-batch; the next turn
    /// records them as interrupted.
    pub transcript: Transcript,
    pub tool_index: usize,
    /// The output each name refers to, by number: set by the newest result
    /// of a call that gave the name, and gone when that call made none.
    /// Edits keep them, as they keep output numbers.
    pub outputs: HashMap<String, usize>,
    pub usage: UsageTotal,
    /// The newest frame: what requests carry besides the messages.
    pub frame: Option<Frame>,
    /// The newest settings, if any were recorded.
    pub settings: Option<Settings>,
    /// Turns begun, and whether the last one has no `done` yet.
    pub turns: u64,
    pub open: bool,
    /// Metadata validation state, reset at every turn boundary.
    traced: bool,
    /// How the last turn that ended did: its outcome, else its error.
    pub ended: Option<std::result::Result<Outcome, String>>,
    /// The children `agent` calls sent messages, by name.
    pub children: BTreeMap<String, Child>,
    /// The log ended in a line cut short, which the next write drops.
    pub torn: bool,
    /// The newest records, up to the tail limit's messages, when kept; and
    /// how many messages fell out before them.
    pub tail: VecDeque<Record>,
    pub skipped: usize,
    shown: usize,
    pub(super) keep: bool,
    /// Messages the tail keeps; `None` is `REPLAY_LIMIT`, `Some(usize::MAX)`
    /// keeps every record the log holds.
    tail_limit: Option<usize>,
    /// What the last policy record allows the next tool result to be.
    expected: Option<Expected>,
}
/// A child of the session: its profile, and how many messages its parent
/// sent it; the user may have sent it others.
#[derive(Clone, Debug, PartialEq)]
pub struct Child {
    pub profile: String,
    pub sent: u64,
}
/// What the policy record allowed for the next tool result.
#[derive(Clone, Copy)]
enum Expected {
    Execution,
    Skipped(Skip),
}
impl History {
    /// A history whose tail keeps `limit` messages, `None` for the web
    /// replay limit.
    pub(super) fn keeping(limit: Option<usize>) -> Self {
        Self {
            tail_limit: limit,
            ..Self::default()
        }
    }
    /// The messages this tail keeps, as the scan that made it set.
    pub(super) fn limit(&self) -> Option<usize> {
        self.tail_limit
    }
    /// Keep `limit` messages: the first line of a log makes a new history,
    /// which must keep the scan's setting.
    pub(super) fn set_limit(&mut self, limit: Option<usize>) {
        self.tail_limit = limit;
    }
    /// A history of `header` alone: its first frame makes the system
    /// message.
    pub(super) fn new(header: Header) -> Self {
        Self {
            header: Some(header),
            ..Self::default()
        }
    }
    /// The number of the output `name` refers to: for a number, that output;
    /// else the one last saved under the name.
    pub fn output(&self, name: &str) -> Option<usize> {
        if !conversation::number(name) {
            return self.outputs.get(name).copied();
        }
        let number: usize = name.parse().ok()?;
        (number < self.tool_index && number.to_string() == name).then_some(number)
    }
    /// The file in the session's directory that `input` `name` reads: the
    /// output `name` refers to, else the newest file the user attached under
    /// that name.
    pub fn input(&self, name: &str) -> Option<String> {
        let attached = || {
            let mut files = self.messages.iter().rev().flat_map(|m| &m.files);
            files
                .find(|file| file.name.as_deref() == Some(name))
                .map(|file| file.file())
        };
        self.output(name).map(artifact).or_else(attached)
    }
    /// The session record: where its commands run.
    pub fn header(&self) -> Option<&Header> {
        self.header.as_ref()
    }
    /// Applies one record, or fails and changes nothing.
    pub(super) fn apply(&mut self, record: Record) -> Result<()> {
        if self.header.is_none() {
            return Err(Error::new("InvalidSession"));
        }
        let kept = self.keep.then(|| record.clone());
        let valid = match &record {
            Record::Frame(frame) => frame.valid(),
            // Every other record follows the first frame.
            _ if self.frame.is_none() => false,
            Record::Settings(settings) => settings.valid(),
            Record::Attempt(attempt) => self.open && attempt.valid(),
            Record::Trace(trace) => self.open && !self.traced && trace.valid(),
            Record::Done {
                outcome,
                error,
                detail,
                at,
                ..
            } => {
                self.open
                    && outcome.is_some() != error.is_some()
                    && valid_failure(error, detail, at)
            }
            Record::Child { name, profile } => {
                conversation::child_named(name)
                    && text::valid_label(profile)
                    && (self.children.get(name)).is_none_or(|child| child.profile == *profile)
            }
            _ => true,
        };
        if !valid {
            return Err(Error::new("InvalidRecord"));
        }
        let mut edited = false;
        match record {
            Record::Message { message } => self.message(message)?,
            Record::Policy(policy) => self.policy(policy)?,
            Record::Edit { messages } => {
                self.edit(messages)?;
                edited = true;
            }
            Record::Frame(frame) => {
                match self.messages.first_mut() {
                    Some(system) => *system = frame.system(),
                    None => self.messages.push(frame.system()),
                }
                self.frame = Some(frame);
            }
            Record::Settings(settings) => self.settings = Some(settings),
            // After a crash a turn may begin while the last one never ended.
            Record::Started { .. } => {
                (self.turns, self.open) = (self.turns + 1, true);
                self.traced = false;
            }
            Record::Trace(_) => self.traced = true,
            Record::Attempt(attempt) => attempt.count(&mut self.usage),
            Record::Done { outcome, error, .. } => {
                self.open = false;
                self.ended = Some(outcome.ok_or_else(|| error.unwrap_or_default()));
            }
            Record::Child { name, profile } => {
                let child = self
                    .children
                    .entry(name)
                    .or_insert(Child { profile, sent: 0 });
                child.sent += 1;
            }
        }
        if let Some(record) = kept {
            if edited {
                self.rebuild_tail();
            } else {
                let message = |record: &Record| matches!(record, Record::Message { .. });
                self.shown += message(&record) as usize;
                self.tail.push_back(record);
                self.trim_tail();
            }
        }
        Ok(())
    }
    /// An edit replaces the conversation; the records of what it dropped
    /// must not be shown again. Keep one message record per message it left,
    /// oldest first, within the tail limit.
    fn rebuild_tail(&mut self) {
        self.tail.clear();
        self.shown = self.messages.len();
        self.skipped = 0;
        self.tail.extend(
            self.messages
                .iter()
                .cloned()
                .map(|message| Record::Message { message }),
        );
        self.trim_tail();
    }
    fn trim_tail(&mut self) {
        let message = |record: &Record| matches!(record, Record::Message { .. });
        while self.shown > self.tail_limit.unwrap_or(REPLAY_LIMIT) {
            if self.tail.pop_front().as_ref().is_some_and(message) {
                (self.shown, self.skipped) = (self.shown - 1, self.skipped + 1);
            }
        }
    }
    fn message(&mut self, message: Message) -> Result<()> {
        check(&message)?;
        let artifact = message.result.as_ref().map(|result| {
            validate_result(result, self.expected)?;
            match result.artifact.as_deref().map(artifact_index) {
                None => Ok(false),
                Some(index) if index == Some(self.tool_index) => Ok(true),
                Some(_) => Err(Error::new("InvalidArtifact")),
            }
        });
        let artifact = artifact.transpose()?.unwrap_or(false);
        // A reply answers something.
        if message.role == Role::Assistant && self.messages.len() == 1 {
            return Err(Error::new("InvalidRecord"));
        }
        let named = (message.tool_call_id.as_deref())
            .and_then(|id| self.pending(id))
            .and_then(Call::output);
        self.transcript.push(&message)?;
        if message.role == Role::Tool {
            self.expected = None;
        }
        match (named, artifact) {
            (Some(name), true) => _ = self.outputs.insert(name, self.tool_index),
            (Some(name), false) => _ = self.outputs.remove(&name),
            (None, _) => {}
        }
        self.tool_index += artifact as usize;
        self.messages.push(message);
        Ok(())
    }
    fn policy(&mut self, policy: PolicyRecord) -> Result<()> {
        let invalid = || Error::new("InvalidRecord");
        let id = &policy.tool_call_id;
        if self.expected.is_some() || self.transcript.pending().front() != Some(id) {
            return Err(invalid());
        }
        let call = self.pending(id).ok_or_else(invalid)?;
        let tool = (call.tool(true, true, true)).map_err(|_| Error::new("InvalidToolArguments"))?;
        let same = match tool {
            Tool::Shell(args) => {
                policy.mcp.is_none()
                    && policy.agent.is_none()
                    && policy.command == Some(args.command)
            }
            Tool::Agent(args) => {
                let sends = matches!(args.action, AgentAction::Send { .. });
                // A known child's message may leave its profile out.
                let profile = match args.action {
                    AgentAction::Send { name, profile, .. } => {
                        profile.or_else(|| Some(self.children.get(&name)?.profile.clone()))
                    }
                    AgentAction::Wait { .. } | AgentAction::Stop { .. } => None,
                };
                policy.command.is_none()
                    && policy.mcp.is_none()
                    && policy.agent == profile
                    && (!sends || profile.is_some() || policy.decision.is_none())
            }
            Tool::Mcp(args) => {
                let McpArguments {
                    server,
                    tool,
                    arguments,
                    ..
                } = args;
                let mcp = McpRecord {
                    server,
                    tool,
                    arguments,
                };
                policy.command.is_none() && policy.agent.is_none() && policy.mcp == Some(mcp)
            }
        };
        if !same {
            return Err(invalid());
        }
        let rules = 1..=policy::RULES as u32;
        if policy
            .rule
            .is_some_and(|rule| !rules.contains(&rule) || policy.decision.is_none())
        {
            return Err(invalid());
        }
        let skip = policy::skip_reason(policy.decision, policy.approval)?;
        self.expected = Some(skip.map_or(Expected::Execution, Expected::Skipped));
        Ok(())
    }
    /// The call `id`, if it is pending.
    fn pending(&self, id: &str) -> Option<&Call> {
        let pending = self.transcript.pending();
        if !pending.iter().any(|pending| pending == id) {
            return None;
        }
        // Pending calls always belong to the latest assistant message.
        (self.messages.iter().rev())
            .find(|m| m.role == Role::Assistant)
            .and_then(|m| m.tool_calls.iter().find(|c| c.id == id))
    }
    /// Replace the conversation. Kept messages stay in order; new ones are
    /// checked where they stand, and every call needs its result. Artifact
    /// numbers and spent usage stay.
    fn edit(&mut self, entries: Vec<Entry>) -> Result<()> {
        let invalid = || Error::new("InvalidRecord");
        let (mut messages, mut last) = (Vec::with_capacity(entries.len()), None);
        for entry in &entries {
            let message = match entry {
                Entry::Keep(n) if last.is_none_or(|last| *n > last) => {
                    last = Some(*n);
                    self.messages.get(*n).ok_or_else(invalid)?
                }
                Entry::Keep(_) => return Err(invalid()),
                Entry::New(message) => {
                    check(message)?;
                    let result = message.result.as_ref();
                    if result.is_some_and(|r| !self.answered(r) && !self.edited(r)) {
                        return Err(Error::new("InvalidToolResult"));
                    }
                    message
                }
            };
            let first = messages.is_empty();
            if first != (message.role == Role::System)
                || (messages.len() == 1 && message.role != Role::User)
            {
                return Err(invalid());
            }
            messages.push(message);
        }
        let transcript = Transcript::new(messages.get(1..).ok_or_else(invalid)?.iter().copied())?;
        if !transcript.pending().is_empty() {
            return Err(Error::new("UnansweredCall"));
        }
        let mut old: Vec<_> = std::mem::take(&mut self.messages)
            .into_iter()
            .map(Some)
            .collect();
        self.messages = (entries.into_iter())
            .map(|entry| match entry {
                Entry::Keep(n) => old[n].take().unwrap(),
                Entry::New(message) => *message,
            })
            .collect();
        self.transcript = transcript;
        self.expected = None;
        self.usage.last = None;
        Ok(())
    }
    /// A result already in the conversation.
    fn answered(&self, result: &ToolResult) -> bool {
        self.messages
            .iter()
            .any(|m| m.result.as_ref() == Some(result))
    }
    /// A result the user wrote: nothing but an existing artifact.
    fn edited(&self, result: &ToolResult) -> bool {
        let artifact = result.artifact.as_deref().map(artifact_index);
        result.status == Status::Edited
            && result.reason.is_none()
            && result.exit_code.is_none()
            && result.signal.is_none()
            && result.output_bytes == 0
            && result.error.is_none()
            && artifact.is_none_or(|n| n.is_some_and(|n| n < self.tool_index))
    }
}

/// Checks a message on its own; the transcript checks its place.
fn check(message: &Message) -> Result<()> {
    let content = message.content.as_deref();
    if content.is_some_and(|s| s.len() > conversation::TEXT_LIMIT) {
        return Err(Error::new("InvalidRecord"));
    }
    wire::check(message)?;
    let valid = match message.role {
        Role::System => false,
        Role::User => content.is_some_and(|s| {
            (!s.is_empty() || !message.files.is_empty()) && s.len() <= PROMPT_LIMIT
        }),
        Role::Assistant => true,
        Role::Tool => message.result.is_some(),
    };
    // A state says where it came from, as a frame does.
    let origin = (message.provider_state.as_ref()).is_none_or(|state| {
        endpoint_url(&state.endpoint).is_ok() && text::valid(&state.model, 256)
    });
    if valid && origin {
        Ok(())
    } else {
        Err(Error::new("InvalidRecord"))
    }
}
/// A result without a policy record can only be `interrupted`, when the
/// process stopped before or while the call ran (naming the artifact if one
/// exists), or skipped as `invalid`, for a call that cannot run.
fn validate_result(result: &ToolResult, expected: Option<Expected>) -> Result<()> {
    let (status, code, signal) = (result.status, result.exit_code, result.signal);
    let quiet = code.is_none() && signal.is_none() && result.output_bytes == 0;
    let error = result.error.as_deref();
    let ran = result.artifact.is_some()
        && result.output_bytes <= conversation::OUTPUT_LIMIT
        && !(code.is_some() && signal.is_some())
        && (status != Status::Exited || code.is_some())
        && (status != Status::Signaled || signal.is_some());
    let valid = match (status, result.reason, expected) {
        (Status::Skipped, Some(Skip::Invalid), None) => {
            quiet
                && result.artifact.is_none()
                && error.is_some_and(|e| text::valid(e, REASON_LIMIT))
        }
        (Status::Interrupted, None, _) => quiet && error.is_none(),
        // Only a deny says why: its program's reason.
        (Status::Skipped, Some(reason), Some(Expected::Skipped(skip))) => {
            reason == skip
                && quiet
                && result.artifact.is_none()
                && error.is_none_or(|e| reason == Skip::Denied && text::valid(e, REASON_LIMIT))
        }
        // The executor's own failure ran the call; the harness's came first.
        (Status::Failed, None, Some(Expected::Execution)) => match error {
            Some(SPAWN_FAILED | CAPTURE_FAILED | CLEANUP_FAILED | SERVER_FAILED) => ran,
            _ => quiet && error.is_some_and(|e| text::valid(e, 256)),
        },
        (Status::Limit, None, Some(Expected::Execution)) => {
            ran && matches!(error, Some("OutputLimit" | "FileLimit"))
        }
        (
            Status::Exited | Status::Signaled | Status::Timeout | Status::Cancelled,
            None,
            Some(Expected::Execution),
        ) => {
            // A view call that succeeded may say why it gave no file.
            let fine = status == Status::Exited && code == Some(0);
            ran && error.is_none_or(|e| fine && text::valid(e, REASON_LIMIT))
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(Error::new("InvalidToolResult"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn an_edit_drops_removed_messages_from_the_display_tail() {
        let header = Header {
            environment: vec!["/bin/sh".into(), "-c".into()].try_into().unwrap(),
            created_ms: 0,
        };
        let mut history = History::new(header);
        history.keep = true;
        history.tail_limit = Some(usize::MAX);
        let frame = Frame {
            endpoint: "http://127.0.0.1:1/model".into(),
            wire: Wire::ChatCompletions,
            model: "fixture".into(),
            effort: None,
            max_tokens: None,
            instructions: "instructions\n".into(),
            tools: Vec::new(),
            extra_body: None,
            cache_ttl: None,
        };
        history.apply(Record::Frame(frame)).unwrap();
        for (role, text) in [
            (Role::User, "one"),
            (Role::Assistant, "a1"),
            (Role::User, "two"),
            (Role::Assistant, "a2"),
        ] {
            history
                .apply(Record::Message {
                    message: Message::text(role, text.into()),
                })
                .unwrap();
        }
        assert_eq!(history.tail.len(), 5);
        history
            .apply(Record::Edit {
                messages: vec![Entry::Keep(0), Entry::Keep(1), Entry::Keep(2)],
            })
            .unwrap();
        assert_eq!(history.messages.len(), 3);
        let shown: Vec<String> = history
            .tail
            .iter()
            .filter_map(|record| match record {
                Record::Message { message } => message.content.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(shown, ["instructions", "one", "a1"]);
        assert_eq!(history.skipped, 0);
    }

    #[test]
    fn completion_outcomes_keep_their_persisted_spellings() {
        for (outcome, encoded) in [
            (Outcome::Completed, "\"completed\""),
            (Outcome::ApprovalRequired, "\"approval_required\""),
        ] {
            assert_eq!(serde_json::to_string(&outcome).unwrap(), encoded);
            assert_eq!(serde_json::from_str::<Outcome>(encoded).unwrap(), outcome);
        }
        assert!(serde_json::from_str::<Outcome>("\"unknown\"").is_err());
    }

    #[test]
    fn canonical_attempt_usage_rejects_unknown_fields() {
        let usage = Usage::parse(&serde_json::json!({
            "prompt_tokens": 3, "completion_tokens": 2
        }))
        .unwrap();
        let attempt = Attempt {
            attempt: 1,
            http_status: 200,
            usage: Some(usage),
            body_sha256: "0123456789abcdef".into(),
            ..Attempt::default()
        };
        assert!(attempt.valid());
        let mut record = serde_json::to_value(Record::Attempt(attempt)).unwrap();
        assert!(serde_json::from_value::<Record>(record.clone()).is_ok());
        record["usage"]["unexpected"] = serde_json::json!({"nested": true});
        assert!(serde_json::from_value::<Record>(record.clone()).is_err());
        // Provider parsing deliberately accepts fields outside canonical Usage.
        assert_eq!(Usage::parse(&record["usage"]).unwrap(), usage);
    }

    #[test]
    fn done_completion_time_is_optional_and_the_helper_leaves_it_unset() {
        let result = Ok(Outcome::Completed);
        let mut record = serde_json::to_value(Record::done(&result, 50)).unwrap();
        assert!(record.get("at_ms").is_none());
        assert!(matches!(
            serde_json::from_value::<Record>(record.clone()).unwrap(),
            Record::Done {
                ms: 50,
                at_ms: None,
                ..
            }
        ));
        record["at_ms"] = serde_json::json!(123);
        assert!(matches!(
            serde_json::from_value::<Record>(record).unwrap(),
            Record::Done {
                ms: 50,
                at_ms: Some(123),
                ..
            }
        ));
    }

    #[test]
    fn reasoning_is_timed_by_the_span_before_the_answer_began() {
        let timed = |reasoning, output_ms, answer_ms| Attempt {
            usage: Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 20,
                cached_tokens: None,
                cache_write_tokens: None,
                cache_write_1h_tokens: None,
                reasoning_tokens: reasoning,
                cost_usd: None,
            }),
            output_ms,
            answer_ms,
            ..Attempt::default()
        };
        // Reasoning counted, and the answer began four seconds after the
        // output did.
        assert_eq!(
            timed(Some(30), Some([100, 5_000]), Some([4_100, 5_000])).thinking(),
            Some(4_000)
        );
        // Under a second of it is a burst, not a section of a turn.
        assert_eq!(
            timed(Some(30), Some([100, 900]), Some([800, 900])).thinking(),
            None
        );
        // No reasoning counted, or no span to time it by.
        assert_eq!(
            timed(None, Some([100, 5_000]), Some([4_100, 5_000])).thinking(),
            None
        );
        assert_eq!(timed(Some(30), Some([100, 5_000]), None).thinking(), None);
        assert_eq!(
            timed(Some(0), Some([100, 5_000]), Some([4_100, 5_000])).thinking(),
            None
        );
    }

    #[test]
    fn decode_is_measured_over_the_output_that_was_timed() {
        let usage = |completion_tokens, reasoning_tokens| Usage {
            prompt_tokens: 10,
            completion_tokens,
            cached_tokens: None,
            cache_write_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens,
            cost_usd: None,
        };
        let attempt = |usage, output_ms, answer_ms, timings| Attempt {
            usage: Some(usage),
            output_ms,
            answer_ms,
            timings,
            ..Attempt::default()
        };
        let (output, answer) = (Some([0, 3000]), Some([2000, 3000]));
        let decode = |usage| attempt(usage, output, answer, None).speed().decode;
        let rate = |tokens, ms| Rate {
            tokens,
            ms,
            measured: true,
        };
        assert_eq!(
            decode(usage(101, None)),
            Some(rate(100, 3000)),
            "reasoning streamed"
        );
        assert_eq!(
            decode(usage(101, Some(40))),
            Some(rate(60, 1000)),
            "reasoning apart"
        );
        let burst = attempt(usage(101, None), Some([0, 300]), Some([200, 300]), None);
        assert_eq!(burst.speed().decode, None, "a burst is timed by buffering");
        assert_eq!(decode(usage(1, None)), None, "one token leaves no interval");
        let server = Speed {
            encode: Some(Rate::default()),
            decode: Some(Rate::default()),
        };
        let timed = attempt(usage(101, None), output, answer, Some(server));
        assert_eq!(timed.speed(), server, "the server's wins");
        assert_eq!(
            attempt(usage(101, None), None, None, None).speed().decode,
            None
        );
    }
}
