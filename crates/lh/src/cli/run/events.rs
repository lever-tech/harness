//! What `lh run --json` prints: the public account of one run.
//!
//! These are not the daemon's messages. That protocol changes with lh, and
//! this one is promised: a field or a type may be added under the same
//! `VERSION`, and nothing is renamed, removed or given another meaning
//! without a new one. `docs/run-json.md` is its reference.
use super::Mine;
use lh_client::record::{EditKind, Record};
use lh_core::{
    conversation::{Exit, Message, Status, ToolMessage},
    error::Error,
    record::Attempt,
};
use lh_host::cancel;
use serde::Serialize;
use std::{io::Write, sync::atomic::Ordering};

/// The version of the events, which the first of them says.
pub(super) const VERSION: u32 = 1;

/// One line of the stream.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Event {
    /// The first line: the session the prompt goes to, and whether this run
    /// made it.
    Session {
        version: u32,
        id: String,
        new: bool,
    },
    /// A turn has the prompt. Until then it waits in the session's queue.
    Started,
    /// The reply that is arriving grew.
    ReasoningDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    /// The deltas since the last `reply` are void: what they said is coming
    /// again, or not at all.
    Discarded,
    /// One request to the model ended.
    Request(Box<Request>),
    /// One message of the model, whole.
    Reply {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        calls: Vec<Call>,
    },
    /// One call of a reply ended, or was not run.
    CallEnded {
        id: String,
        status: Status,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
        /// What the model reads of it.
        output: String,
    },
    /// The context was refreshed: the model goes on with the newest of it.
    Refreshed,
    /// A call waits for a person, and this run leaves it to them.
    Approval {
        id: String,
        why: String,
    },
    /// The last line, always: nothing more comes.
    End(End),
}

/// A call as the model made it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct Call {
    id: String,
    tool: String,
    /// The arguments as the model wrote them, which may be no JSON.
    arguments: String,
}

/// What one request took, and why it failed where it did.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(super) struct Request {
    attempt: u32,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Problem>,
    /// The request goes again after this long.
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
}

/// The provider's count of one request. The cached part is of the input, and
/// the reasoning of the output.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    cached_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_tokens: Option<u64>,
}

/// What went wrong: a name to match on, and words for a person.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct Problem {
    pub(super) name: String,
    pub(super) message: String,
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct End {
    outcome: Outcome,
    /// What the process exits with.
    exit_code: u8,
    /// The final reply, as a run without `--json` prints it.
    reply: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Problem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Completed,
    ApprovalRequired,
    Cancelled,
    /// This run was hung up on. The turn goes on without it.
    Detached,
    Failed,
}

impl Event {
    /// What a record of this run's turn says to the reader of its stream:
    /// nothing, where it is lh's own bookkeeping.
    pub(super) fn of(record: &Record) -> Option<Self> {
        match record {
            Record::Attempt(attempt) => Some(Self::Request(Box::new(attempt.into()))),
            Record::Edit(edit) if edit.kind == EditKind::Compaction => Some(Self::Refreshed),
            Record::Message { message, .. } => Self::said(message),
            _ => None,
        }
    }

    fn said(message: &Message) -> Option<Self> {
        match message {
            Message::Assistant(reply) => Some(Self::Reply {
                text: reply.content.clone().unwrap_or_default(),
                reasoning: reply.reasoning.clone(),
                calls: reply.tool_calls.iter().map(Call::from).collect(),
            }),

            Message::Tool(tool) => Some(Self::ended(tool)),

            _ => None,
        }
    }

    fn ended(tool: &ToolMessage) -> Self {
        let exit_code = match tool.result.end.exit() {
            Some(Exit::Code(code)) => Some(code),
            _ => None,
        };

        Self::CallEnded {
            id: tool.tool_call_id.clone(),
            status: tool.result.end.status(),
            exit_code,
            elapsed_ms: tool.result.elapsed_ms,
            output: tool.content.clone(),
        }
    }

    /// Writes it as one line, which reaches the reader before the next.
    pub(super) fn write(&self, out: &mut dyn Write) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(self).map_err(std::io::Error::from)?;
        line.push(b'\n');

        out.write_all(&line)?;
        out.flush()
    }
}

impl From<&lh_core::conversation::Call> for Call {
    fn from(call: &lh_core::conversation::Call) -> Self {
        Self {
            id: call.id.clone(),
            tool: call.function.name.clone(),
            arguments: call.function.arguments.clone(),
        }
    }
}

impl From<&Attempt> for Request {
    fn from(attempt: &Attempt) -> Self {
        let error = attempt
            .error
            .as_deref()
            .map(|name| Problem::new(name, attempt.detail.as_deref()));

        let usage = attempt.usage.as_ref().map(|usage| Usage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cached_tokens: usage.cached_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            reasoning_tokens: usage.reasoning_tokens,
        });

        let reported = attempt.usage.as_ref().and_then(|usage| usage.cost_usd);

        Self {
            attempt: attempt.attempt,
            elapsed_ms: attempt.ms,
            // Zero is a request no answer came to.
            http_status: Some(attempt.http_status).filter(|status| *status > 0),
            error,
            retry_ms: attempt.retry_ms,
            usage,
            cost_usd: reported.or(attempt.cost_usd_estimate),
        }
    }
}

impl Problem {
    /// The words are the name where there are no better ones, and do not
    /// begin by repeating it where there are.
    pub(super) fn new(name: &str, message: Option<&str>) -> Self {
        let message = message.unwrap_or(name);
        let words = message
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix(": "))
            .unwrap_or(message);

        Self {
            name: name.to_owned(),
            message: words.to_owned(),
        }
    }
}

impl From<&Error> for Problem {
    fn from(error: &Error) -> Self {
        Self::new(error.name(), Some(&error.report(false)))
    }
}

impl End {
    /// The end of a run that followed its prompt and leaves with `code`.
    pub(super) fn of(mine: &mut Mine, code: u8) -> Self {
        let hung_up = cancel::CANCELLED.load(Ordering::Acquire) && !cancel::requested();

        let outcome = match code {
            0 => Outcome::Completed,
            4 => Outcome::ApprovalRequired,
            130 if hung_up => Outcome::Detached,
            130 => Outcome::Cancelled,
            _ => Outcome::Failed,
        };

        // A run asked to stop has no reply, only what was said until then.
        let reply = match mine.stopping {
            true => String::new(),
            false => std::mem::take(&mut mine.answer),
        };

        Self {
            outcome,
            exit_code: code,
            reply,
            error: mine.problem.take(),
        }
    }

    /// The end of a run that failed itself, whatever became of its prompt.
    pub(super) fn failed(error: &Error) -> Self {
        let (outcome, exit_code) = match error.name() == Error::CANCELLED || cancel::requested() {
            true => (Outcome::Cancelled, 130),
            false => (Outcome::Failed, super::exit_code(error.name())),
        };

        Self {
            outcome,
            exit_code,
            reply: String::new(),
            error: Some(error.into()),
        }
    }
}

#[cfg(test)]
mod tests;
