//! What a running turn's lines say: the phase it is in, the chunk it streams,
//! how loudly a note shows, and one line's payload. The runtime holds the
//! lines of its latest run in memory; views read them through it.
use crate::record::Failure;
use serde::{Deserialize, Serialize};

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

/// One line's own payload. Every line also carries its run and log offset.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    Diagnostic(crate::diagnostic::Diagnostic),
    Status {
        status: Option<crate::status::Status>,
    },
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
    /// End the live compaction phase; successful numbers live in the Edit.
    /// `failure` is nested, not flattened: it carries its own `at`, and one
    /// object may not hold two of them.
    Compacted {
        failure: Failure,
    },
}
impl Kind {
    pub fn is_delta(&self) -> bool {
        matches!(self, Self::Delta { .. })
    }
    /// The event this line reports: the inverse of a turn's report. Records
    /// are not here; they come from the log, which holds them.
    pub fn event(self) -> crate::event::Event {
        use crate::event::Event;
        match self {
            Self::Diagnostic(diagnostic) => {
                Event::Record(crate::record::Record::Diagnostic(diagnostic))
            }
            Self::Status { status } => Event::Status { status },
            Self::State { name } => match name {
                Phase::Requested => Event::Requested,
                Phase::Generating => Event::Generating,
                Phase::Dropping => Event::Dropped,
                Phase::Compacting => Event::Compacting,
            },
            Self::Delta {
                kind,
                content,
                elapsed_ms,
            } => match kind {
                Chunk::Text => Event::Text { content },
                // A redacted reasoning delta is its presence.
                Chunk::Reasoning => Event::Reasoning {
                    content,
                    elapsed_ms: elapsed_ms.unwrap_or(0),
                },
            },
            Self::Note { content, level } => match level {
                Level::Warning => Event::Warning { content },
                Level::Detail => Event::Note { content },
            },
            Self::Compacted { failure } => Event::Compacted { failure },
        }
    }
}
