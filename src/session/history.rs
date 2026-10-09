//! The conversation a log holds, and the records that change it. Every
//! record is checked against the history before it, so a log either loads
//! whole or not at all.
use super::{Header, artifact_index};
use crate::{
    config::valid_name,
    conversation::{
        self, CAPTURE_FAILED, CLEANUP_FAILED, Message, PROMPT_LIMIT, REASON_LIMIT, Role,
        SPAWN_FAILED, Skip, Status, ToolResult, Transcript,
    },
    error::{Error, Result},
    file,
    policy::{self, Approval, Decision},
    text,
    turn::Outcome,
    usage::{Rate, Speed, Usage, UsageTotal},
    wire::{Effort, Wire},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};

/// Messages a history keeps in its tail, to show when a session opens.
pub const REPLAY_LIMIT: usize = 64;
/// A failure's facts in one line, cut to this many bytes.
const DETAIL_LIMIT: usize = 4096;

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
    /// What `:name`, `:cd`, `:profile`, or `:effort` changed between turns.
    Settings(Settings),
    /// A turn begins, numbered from 1, at a wall-clock time.
    Started {
        turn: u64,
        at_ms: u64,
        settings: Settings,
    },
    Attempt(Attempt),
    /// The end of a turn, `ms` after it began.
    Done {
        outcome: Option<Outcome>,
        error: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        at: Option<String>,
        ms: u64,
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
    pub command: String,
    pub cwd: PathBuf,
    pub decision: Option<Decision>,
    pub approval: Option<Approval>,
}
/// What a turn runs with and the request never carries: the session's name,
/// where commands run, and the profile and explicit effort that answer.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub name: Option<String>,
    pub cwd: PathBuf,
    pub profile: String,
    pub effort: Option<Effort>,
}
impl Settings {
    fn valid(&self) -> bool {
        self.name.as_deref().is_none_or(valid_name)
            && valid_name(&self.profile)
            && self.cwd.is_absolute()
            && file::resolve(Path::new("/"), &self.cwd).is_ok_and(|cwd| cwd == self.cwd)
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
}
impl Attempt {
    fn valid(&self) -> bool {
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
    /// What it adds to `total`: a reply's tokens and speed; or, for one that
    /// failed after output began, tokens spent but never counted.
    pub fn count(&self, total: &mut UsageTotal) {
        if self.error.is_none() {
            total.add(self.usage);
            total.timed(self.speed());
        } else if self.output_ms.is_some() {
            total.add(None);
        }
    }
}
/// How a record or event names a failure: `error`, the name scripts match;
/// then `detail`, its facts in one line, when it has any, and `at`, where in
/// lh it was made.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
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
    pub usage: UsageTotal,
    /// The newest settings, if any were recorded.
    pub settings: Option<Settings>,
    /// Turns begun, and whether the last one has no `done` yet.
    pub turns: u64,
    pub open: bool,
    /// The log ended in a line cut short, which the next write drops.
    pub torn: bool,
    /// The newest records, up to `REPLAY_LIMIT` messages, when kept; and how
    /// many messages fell out before them.
    pub tail: VecDeque<Record>,
    pub skipped: usize,
    shown: usize,
    pub(super) keep: bool,
    /// What the last policy record allows the next tool result to be.
    expected: Option<Expected>,
}
/// What the policy record allowed for the next tool result.
#[derive(Clone, Copy)]
enum Expected {
    Execution,
    Skipped(Skip),
}
impl History {
    pub(super) fn new(header: Header) -> Self {
        // The system message is the user's instructions alone: the harness
        // injects nothing about the session or the system around it.
        let instructions = Message::text(Role::System, header.instructions.trim_end().to_owned());
        Self {
            header: Some(header),
            messages: vec![instructions],
            ..Self::default()
        }
    }
    /// Where commands run: as the settings last said, else where the session
    /// began.
    pub fn cwd(&self) -> Option<&Path> {
        let settings = self.settings.as_ref().map(|s| s.cwd.as_path());
        settings.or(self.header.as_ref().map(|h| h.cwd.as_path()))
    }
    pub(super) fn check(&self, expected: &Header) -> Result<()> {
        // Named field by field, so a new one cannot be missed.
        let Header {
            endpoint,
            model,
            wire,
            auth_mode,
            // Not part of the session's identity: it is where commands
            // happen to run, and `:cd` may move it mid-session.
            cwd: _,
            shell,
            instructions,
            created_ms: _,
        } = self.header.as_ref().ok_or(Error::new("InvalidSession"))?;
        if *endpoint != expected.endpoint
            || *model != expected.model
            || *wire != expected.wire
            || *auth_mode != expected.auth_mode
            || *shell != expected.shell
            || *instructions != expected.instructions
        {
            return Err(Error::new("SessionConfigMismatch"));
        }
        Ok(())
    }
    /// Applies one record, or fails and changes nothing.
    pub(super) fn apply(&mut self, record: Record) -> Result<()> {
        let wire = self
            .header
            .as_ref()
            .ok_or(Error::new("InvalidSession"))?
            .wire;
        let kept = self.keep.then(|| record.clone());
        let valid = match &record {
            Record::Settings(settings) => settings.valid(),
            // After a crash a turn may begin while the last one never ended.
            Record::Started { turn, settings, .. } => *turn == self.turns + 1 && settings.valid(),
            Record::Attempt(attempt) => self.open && attempt.valid(),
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
            _ => true,
        };
        if !valid {
            return Err(Error::new("InvalidRecord"));
        }
        match record {
            Record::Message { message } => self.message(wire, message)?,
            Record::Policy(policy) => self.policy(policy)?,
            Record::Edit { messages } => self.edit(wire, messages)?,
            Record::Settings(settings) => self.settings = Some(settings),
            Record::Started { turn, settings, .. } => {
                (self.turns, self.open, self.settings) = (turn, true, Some(settings));
            }
            Record::Attempt(attempt) => attempt.count(&mut self.usage),
            Record::Done { .. } => self.open = false,
        }
        if let Some(record) = kept {
            let message = |record: &Record| matches!(record, Record::Message { .. });
            self.shown += message(&record) as usize;
            self.tail.push_back(record);
            while self.shown > REPLAY_LIMIT {
                if self.tail.pop_front().as_ref().is_some_and(message) {
                    (self.shown, self.skipped) = (self.shown - 1, self.skipped + 1);
                }
            }
        }
        Ok(())
    }
    fn message(&mut self, wire: Wire, message: Message) -> Result<()> {
        check(wire, &message)?;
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
        self.transcript.push(&message)?;
        if message.role == Role::Tool {
            self.expected = None;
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
        // Pending calls always belong to the latest assistant message.
        let call = (self.messages.iter().rev())
            .find(|m| m.role == Role::Assistant)
            .and_then(|m| m.tool_calls.iter().find(|c| &c.id == id))
            .ok_or_else(invalid)?;
        let args = (call.arguments(true)).map_err(|_| Error::new("InvalidToolArguments"))?;
        // The recorded `cwd` is audit detail, not identity: a `:cd` may have
        // moved where the call ran, so only the command must still match.
        if policy.command != args.command {
            return Err(invalid());
        }
        let skip = policy::skip_reason(policy.decision.map(|d| d.action), policy.approval)?;
        self.expected = Some(skip.map_or(Expected::Execution, Expected::Skipped));
        Ok(())
    }
    /// Replace the conversation. Kept messages stay in order; new ones are
    /// checked where they stand, and every call needs its result. Artifact
    /// numbers and spent usage stay.
    fn edit(&mut self, wire: Wire, entries: Vec<Entry>) -> Result<()> {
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
                    check(wire, message)?;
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
fn check(wire: Wire, message: &Message) -> Result<()> {
    let content = message.content.as_deref();
    if content.is_some_and(|s| s.len() > conversation::TEXT_LIMIT) {
        return Err(Error::new("InvalidRecord"));
    }
    wire.check(message)?;
    let valid = match message.role {
        Role::System => false,
        Role::User => content.is_some_and(|s| {
            (!s.is_empty() || !message.files.is_empty()) && s.len() <= PROMPT_LIMIT
        }),
        Role::Assistant => true,
        Role::Tool => message.result.is_some(),
    };
    if valid {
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
        (Status::Skipped, Some(reason), Some(Expected::Skipped(skip))) => {
            reason == skip && quiet && error.is_none() && result.artifact.is_none()
        }
        // The executor's own failure ran the call; the harness's came first.
        (Status::Failed, None, Some(Expected::Execution)) => match error {
            Some(SPAWN_FAILED | CAPTURE_FAILED | CLEANUP_FAILED) => ran,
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
    fn decode_is_measured_over_the_output_that_was_timed() {
        let usage = |completion_tokens, reasoning_tokens| Usage {
            prompt_tokens: 10,
            completion_tokens,
            cached_tokens: None,
            cache_write_tokens: None,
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
