//! What a running turn's lines say: the phase it is in, the chunk it streams,
//! how loudly a note shows, how it ended, and one line's payload. Writing and
//! reading the file those lines land in is the host's.
use crate::record::Failure;
use serde::{Deserialize, Serialize};

/// The name of the live file of run `run` of the runtime `incarnation`, in
/// the session's directory beside its log: the one spelling every writer and
/// reader uses.
pub fn file_name(incarnation: &str, run: u64) -> String {
    format!("live-{incarnation}-{run}.jsonl")
}
/// `name` names a live file of some run.
pub fn is_file_name(name: &str) -> bool {
    name.starts_with("live-") && name.ends_with(".jsonl")
}

/// What the turn reported before it said anything. It replaces the log's
/// `requested`, `generating`, `dropped`, `compacting` and `compacted`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Requested,
    Generating,
    /// The text streamed so far is not kept; the reply starts over.
    Dropping,
    Compacting,
}

/// What a `delta` streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Chunk {
    Text,
    Reasoning,
}

/// How loudly a `note` shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Warning,
    Detail,
}

/// How a turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Done,
    Failed,
    Aborted,
}

/// One line's own payload. Every line also carries its run, turn and offset.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    State {
        name: Phase,
    },
    Delta {
        kind: Chunk,
        content: String,
        /// Since the attempt began, when this chunk arrived.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
    },
    Note {
        content: String,
        level: Level,
    },
    /// The end of a compaction, with the numbers a state line cannot carry.
    /// `failure` is nested, not flattened: it carries its own `at`, and one
    /// object may not hold two of them.
    Compacted {
        removed: usize,
        failure: Failure,
    },
    /// A call waiting for the user: `id` is what an answer names, `call` is
    /// the command, the MCP call, or the message to a child, as it is shown.
    Approval {
        id: u64,
        tool_call_id: String,
        call: String,
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<String>,
    },
    /// Another view answered, or cancellation closed this question.
    Resolved {
        id: u64,
    },
    /// An accepted input was not sent. The text comes back for editing; it is
    /// not permission to send it again.
    Returned {
        sequence: u64,
        text: String,
    },
    /// The turn is over. `done_at` is the log length its `done` record ends
    /// at, and `None` when the turn wrote none.
    TurnEnd {
        disposition: Disposition,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        done_at: Option<u64>,
    },
}
impl Kind {
    pub fn is_delta(&self) -> bool {
        matches!(self, Self::Delta { .. })
    }
    /// Whether this line closes the turn.
    pub fn ends(&self) -> bool {
        matches!(self, Self::TurnEnd { .. })
    }
}
