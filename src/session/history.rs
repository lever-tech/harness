//! The conversation a log holds, and the records that change it. Every
//! record is checked against the history before it, so a log either loads
//! whole or not at all.
use super::{Header, artifact_index};
use crate::{
    conversation::{
        self, Message, PROMPT_LIMIT, REASON_LIMIT, Role, Status, ToolResult, Transcript,
    },
    error::{Error, Result},
    policy::{self, Approval, Decision},
    text,
    usage::{Usage, UsageTotal},
    wire::Wire,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// One log line after the session record.
#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Record {
    Message {
        message: Message,
        usage: Option<Usage>,
    },
    Policy(PolicyRecord),
    /// The conversation as the user rewrote it.
    Edit {
        messages: Vec<Entry>,
    },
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
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRecord {
    pub tool_call_id: String,
    pub command: String,
    pub cwd: PathBuf,
    pub decision: Option<Decision>,
    pub approval: Option<Approval>,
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
    /// What the last policy record allows the next tool result to be.
    expected: Option<Expected>,
}
/// What the policy record allowed for the next tool result.
#[derive(Clone, Copy)]
enum Expected {
    Execution,
    Skipped(Status),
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
        match record {
            Record::Message { message, usage } => self.message(wire, message, usage),
            Record::Policy(policy) => self.policy(policy),
            Record::Edit { messages } => self.edit(wire, messages),
        }
    }
    fn message(&mut self, wire: Wire, message: Message, usage: Option<Usage>) -> Result<()> {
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
        let answer = message.role == Role::Assistant;
        if (usage.is_some() && !answer) || (answer && self.messages.len() == 1) {
            return Err(Error::new("InvalidRecord"));
        }
        self.transcript.push(&message)?;
        if message.role == Role::Tool {
            self.expected = None;
        }
        self.tool_index += artifact as usize;
        if answer {
            self.usage.add(usage);
        }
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
            .and_then(|m| {
                let mut runnable = m.tool_calls.iter().take(conversation::RUN_LIMIT);
                runnable.find(|c| &c.id == id)
            })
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
/// exists), or `invalid`, for a call that cannot run.
fn validate_result(result: &ToolResult, expected: Option<Expected>) -> Result<()> {
    let (code, signal) = (result.exit_code, result.signal);
    let quiet = code.is_none() && signal.is_none() && result.output_bytes == 0;
    let error = result.error.as_deref();
    let valid = match (result.status, expected) {
        (Status::Interrupted, _) => quiet && error.is_none(),
        (Status::Invalid, None) => {
            quiet
                && result.artifact.is_none()
                && error.is_some_and(|e| text::valid(e, REASON_LIMIT))
        }
        (_, None) => false,
        (status, Some(Expected::Skipped(reason))) => {
            status == reason && quiet && error.is_none() && result.artifact.is_none()
        }
        (Status::Failed, Some(Expected::Execution)) => {
            quiet && error.is_some_and(|e| text::valid(e, 256))
        }
        (status, Some(Expected::Execution)) => {
            // A view call that succeeded may say why it gave no file.
            let fine = status == Status::Exited && code == Some(0);
            status.ran()
                && error.is_none_or(|e| fine && text::valid(e, REASON_LIMIT))
                && result.artifact.is_some()
                && result.output_bytes <= conversation::OUTPUT_LIMIT
                && !(code.is_some() && signal.is_some())
                && (status != Status::Exited || code.is_some())
                && (status != Status::Signaled || signal.is_some())
        }
    };
    if valid {
        Ok(())
    } else {
        Err(Error::new("InvalidToolResult"))
    }
}
