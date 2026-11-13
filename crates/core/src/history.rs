//! The conversation a log holds, and the records that change it. Every
//! record is checked against the history before it, so a log either loads
//! whole or not at all.
use crate::conversation::{artifact, artifact_index};
use crate::record::valid_failure;
use crate::{
    conversation::{
        self, AgentAction, CAPTURE_FAILED, CLEANUP_FAILED, Call, McpArguments, Message,
        PROMPT_LIMIT, REASON_LIMIT, Role, SERVER_FAILED, SPAWN_FAILED, Skip, Status, Tool,
        ToolResult, Transcript,
    },
    text,
    usage::UsageTotal,
};
use crate::{
    error::{Error, Result},
    policy,
    url::Url,
    wire,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use crate::record::{
    Child, Entry, Frame, Header, McpRecord, Outcome, PolicyRecord, REPLAY_LIMIT, Record, Settings,
    WHY_LIMIT,
};

#[derive(Default)]
pub struct History {
    header: Option<Header>,
    /// Chronological display order; message sources survive context edits.
    pub display: Vec<crate::projection::Display>,
    /// One past the last row a view opens on. A refresh bill does append a row,
    /// but a trailing one never advances this: an initial read would then scan a
    /// dense suffix of bills it does not show.
    pub display_end: usize,
    /// Semantic replay start for each chronological display item.
    pub display_contexts: Vec<usize>,
    // Conservatively retain call/thinking context until a user boundary. The
    // owner does not implement Markdown to guess whether a reply closes it.
    display_group: bool,
    pub sources: Vec<crate::projection::Source>,
    archived: BTreeMap<crate::projection::Source, Message>,
    source_end: u64,
    boundaries: BTreeSet<u64>,
    context: Vec<(u64, ContextChange)>,
    pub rewind_points: Vec<RewindPoint>,
    /// End of the newest context edit; fences private context reads.
    /// Display ranks remain chronological across this revision.
    pub order: u64,
    pub epoch: u64,
    pub completed: Option<u64>,
    pub dispatches: BTreeMap<String, crate::record::Dispatch>,
    /// Durable child admission evidence, independent of edits and input retirement.
    pub delegated: BTreeSet<crate::record::Dispatch>,
    policy_end: u64,
    policy_turn: u64,
    batch_source: crate::projection::Source,
    /// Original unresolved sends survive authoring independently of active IDs.
    original_children: BTreeMap<(u64, crate::projection::Source, String), OriginalChild>,
    pub messages: Vec<Message>,
    /// Tool declarations required by the active conversation, maintained on edits.
    pub used_mcp: bool,
    pub used_agent: bool,
    /// Typed prompt indices in the active conversation, rebuilt only on an edit.
    pub prompts: Vec<usize>,
    /// Delivery state is independent of the active conversation.
    pub inputs: crate::input::Ledger,
    /// Pending calls mean the process stopped mid-batch; the next turn
    /// records them as interrupted.
    pub transcript: Transcript,
    pub tool_index: usize,
    artifacts: BTreeSet<usize>,
    /// The output each name refers to, by number: set by the newest result
    /// of a call that gave the name, and gone when that call made none.
    /// Edits keep them, as they keep output numbers.
    pub outputs: HashMap<String, usize>,
    pub usage: UsageTotal,
    /// Provider input usage and the projection length it measured. Summary
    /// requests are billed, but never replace this context measurement.
    usage_context: Option<(u64, usize)>,
    /// Cache-refresh billing, kept apart from inference context and speeds.
    pub warming: UsageTotal,
    pub warm_requests: usize,
    /// The newest frame: what requests carry besides the messages.
    pub frame: Option<Frame>,
    pub settings: Option<Settings>,
    /// Turns begun, and whether the last one has no `done` yet.
    pub turns: u64,
    /// When the newest turn began, as its record timed it.
    pub started_ms: Option<u64>,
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
    /// Even an idle session retains at most REPLAY_LIMIT warm exchanges in its
    /// display tail. Lifetime accounting above always folds every record.
    tail_warms: usize,
    /// Whether `tail` keeps a copy of each record applied.
    pub keep: bool,
    /// Messages the tail keeps; `None` is `REPLAY_LIMIT`, `Some(usize::MAX)`
    /// keeps every message. Warm exchange metadata is capped separately.
    tail_limit: Option<usize>,
    /// What the last policy record allows the next tool result to be.
    expected: HashMap<String, Expected>,
    /// Once results begin, no additional decision may be added to this batch.
    resolving: bool,
    batch_profiles: BTreeMap<String, String>,
}
enum ContextChange {
    Append(crate::projection::Source),
    System(crate::projection::Source),
    Replace(Vec<crate::projection::Source>),
}

pub struct RewindPoint {
    pub to: u64,
    pub source: crate::projection::Source,
}

struct OriginalChild {
    name: String,
    profile: String,
    dispatch: crate::record::Dispatch,
}
/// What the policy record allowed for the next tool result.
#[derive(Clone, Copy)]
enum Expected {
    Execution(usize),
    Skipped(Skip),
}
include!("history/fold.rs");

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
        Url::endpoint(&state.endpoint).is_ok() && text::valid(&state.model, 256)
    });
    if valid && origin {
        Ok(())
    } else {
        Err(Error::new("InvalidRecord"))
    }
}
/// Without an original policy a call is invalid or NotRun. Only an allow
/// can justify Interrupted and its reserved artifact after a crash.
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
        (Status::Skipped, Some(Skip::Invalid), None | Some(Expected::Execution(_))) => {
            quiet
                && result.artifact.is_none()
                && error.is_some_and(|e| text::valid(e, REASON_LIMIT))
        }
        (Status::Interrupted, None, Some(Expected::Execution(_))) => quiet && error.is_none(),
        (Status::Skipped, Some(Skip::NotRun), None) => {
            quiet && result.artifact.is_none() && error.is_none()
        }
        (Status::Skipped, Some(Skip::NotRun), Some(Expected::Execution(_))) => {
            quiet && result.artifact.is_none() && error.is_none()
        }
        // Only a deny says why: its program's reason.
        (Status::Skipped, Some(reason), Some(Expected::Skipped(skip))) => {
            reason == skip
                && quiet
                && result.artifact.is_none()
                && error.is_none_or(|e| reason == Skip::Denied && text::valid(e, REASON_LIMIT))
        }
        // The executor's own failure ran the call; the harness's came first.
        (Status::Failed, None, Some(Expected::Execution(_))) => match error {
            Some(SPAWN_FAILED | CAPTURE_FAILED | CLEANUP_FAILED | SERVER_FAILED) => ran,
            _ => quiet && error.is_some_and(|e| text::valid(e, 256)),
        },
        (Status::Limit, None, Some(Expected::Execution(_))) => {
            ran && matches!(error, Some("OutputLimit" | "FileLimit"))
        }
        (
            Status::Exited | Status::Signaled | Status::Timeout | Status::Cancelled,
            None,
            Some(Expected::Execution(_)),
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
pub(crate) mod tests {
    include!("history/tests_0.rs");
}
