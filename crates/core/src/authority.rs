//! What the session authority says: the input it sends back, the run a turn
//! that finished or failed leaves behind, and the live-line payload a view
//! folds. Sockets, ownership, clocks, and process state are the host's.
use crate::{
    error::{Error, Result},
    record::{Outcome, Record},
};
use serde::{Deserialize, Serialize};

/// A concrete presentation of an unchanged execution request. No permission
/// grant ever crosses the socket.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Question {
    pub id: u64,
    pub run: u64,
    pub tool_call_id: String,
    pub call: String,
    pub details: String,
    pub child: Option<String>,
    pub why: String,
}
impl Question {
    /// A question about one call of one run. What a view shows of the call,
    /// and the rule that asks, are filled in where the request is read.
    pub fn new(id: u64, run: u64, tool_call_id: String, why: String) -> Self {
        Self {
            id,
            run,
            tool_call_id,
            call: String::new(),
            details: String::new(),
            child: None,
            why,
        }
    }
    /// Replace a complete snapshot. Resolve removed/replaced questions before
    /// presenting the added IDs. A run change never reuses the old target.
    /// Keys sort by global question ID, then run, preserving authority order.
    /// Keep delivery and answers out of this fold: views are not approvers.
    pub fn replace(
        current: &mut std::collections::BTreeMap<(u64, u64), Self>,
        questions: Vec<Self>,
    ) -> (Vec<Self>, Vec<(u64, u64)>) {
        let next: std::collections::BTreeMap<_, _> =
            questions.into_iter().map(|q| ((q.id, q.run), q)).collect();
        let added = next
            .keys()
            .filter(|id| !current.contains_key(*id))
            .copied()
            .collect();
        let resolved = std::mem::replace(current, next)
            .into_iter()
            .filter_map(|(id, old)| (!current.contains_key(&id)).then_some(old))
            .collect();
        (resolved, added)
    }
}

use crate::live::Level;

/// A durable journal receipt. Run/control and queue presentation are separate:
/// this identity survives reconnect, follow-ups and runtime reincarnation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub input: u64,
    pub client: String,
    pub id: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Returned {
    pub receipt: Receipt,
    pub text: String,
    /// Sticky Started fence: work may have spent before insertion. The
    /// recipient must check before deliberately resubmitting this draft.
    pub fenced: bool,
    /// Frozen delivery generation, scoped by the command connection's
    /// incarnation, canonical session and exact receiving view. Every entry
    /// in a batch has this same value. Only complete foreground application
    /// permits acknowledgment; neither observation nor socket output does.
    pub sequence: u64,
}

/// The status token every view shows while a session's log is faulted: a
/// write or sync failed, so the session takes no more records and starts no
/// follow-up until it is reopened.
pub const LOG_FAILED: &str = "log failed · reopen";

/// A warning or a detail line the authority published, with the sequence it
/// published at. Ephemeral: a warning may echo what the provider said, so no
/// file holds one, and a view that joins after it still reads it from the
/// status. Nothing replays it, and a reset clears whatever a view kept.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub seq: u64,
    pub level: Level,
    pub text: String,
}

/// Private local completion diagnostics, not a public HTTP event. Keep the
/// typed error's pretty field lines and raw reopen path; Done.detail is a
/// separate one-line presentation and cannot reconstruct either.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Diagnostic {
    pub report: String,
    pub files: Option<Vec<u8>>,
}
impl std::fmt::Debug for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Diagnostic").finish_non_exhaustive()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Finished {
    pub run: u64,
    /// This run published a verified log-backed Done at log_end. When false,
    /// the result is transient; adapters must not assume a Done event exists.
    pub recorded: bool,
    /// The original Done only when it was not written to the log. Preserve
    /// its dynamic error/detail exactly; durable Done is read from the log.
    /// None is possible if the engine unwound without emitting a Done.
    pub done: Option<Record>,
    /// The original Err presentation, for local scripted stderr only.
    pub diagnostic: Option<Diagnostic>,
    pub outcome: Option<Outcome>,
    /// A name only, never credentials, provider bodies, or Error facts.
    pub error: Option<String>,
    pub log_end: Option<u64>,
    pub sequence: u64,
}
impl std::fmt::Debug for Finished {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never turn captured dynamic failure details into runtime diagnostics.
        f.debug_struct("Finished")
            .field("run", &self.run)
            .field("recorded", &self.recorded)
            .field("done", &self.done.is_some())
            .field("diagnostic", &self.diagnostic.is_some())
            .field("outcome", &self.outcome)
            .field("error", &self.error)
            .field("log_end", &self.log_end)
            .field("sequence", &self.sequence)
            .finish()
    }
}

/// What the turn that just ended reported, when the log's own `Done` cannot
/// say it: a refused request or an unwind never wrote one. Memory only,
/// because it may echo what the provider said, which no file holds.
#[derive(Clone, Deserialize, Serialize)]
pub struct Failure {
    pub run: u64,
    /// The log holds this run's `Done`: the file is the record, not this.
    pub recorded: bool,
    /// The `Done` the turn reported and the log does not hold, exactly as the
    /// turn built it. A view draws the row from it, so a refused turn ends on
    /// screen as it would have in the log.
    pub done: Option<Record>,
    pub outcome: Option<Outcome>,
    pub error: Option<String>,
    /// The original error's pretty fields and reopen path. Never credentials
    /// or provider bodies.
    pub diagnostic: Option<Diagnostic>,
}
impl Failure {
    /// What the turn reported, in the shape a caller keeps: an outcome, or
    /// the name of the error the authority may not spell out. These three
    /// say something the view acts on; anything else is the turn's own
    /// failure, which the log or this record already told it.
    pub fn result(&self) -> Result<Outcome> {
        failure_result(self.outcome, self.error.as_deref())
    }
}

/// One allocation-free classification for native and wire failure values.
/// An error takes precedence over the outcome; dynamic names stay private.
pub(crate) fn failure_result(outcome: Option<Outcome>, error: Option<&str>) -> Result<Outcome> {
    match error {
        None => Ok(outcome.unwrap_or(Outcome::Completed)),
        Some("Cancelled") => Err(Error::new(Error::CANCELLED)),
        Some("SessionChanged") => Err(Error::new("SessionChanged")),
        Some("SessionBusy") => Err(Error::new("SessionBusy")),
        Some(_) => Err(Error::new("RemoteTurnFailed")),
    }
}
impl std::fmt::Debug for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Failure")
            .field("run", &self.run)
            .field("outcome", &self.outcome)
            .field("error", &self.error)
            .field("diagnostic", &self.diagnostic.is_some())
            .finish()
    }
}
