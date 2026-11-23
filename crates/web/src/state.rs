//! What one exchange answers: the lines to send, and the state to render.
//!
//! Every field is a value the coordinator worked out from the owner's own
//! lines. A page adds no state of its own to this and invents nothing: it
//! words, places and styles what is here. Integer identifiers are strings
//! on the way out, because a page's numbers are not this one's.
use serde::Serialize;

/// One answer of the coordinator: what to send, what to show.
#[derive(Serialize)]
pub struct Answer<'a> {
    /// Lines of the owner's to send up, in order, each without a line feed.
    pub up: Vec<String>,
    pub state: State,
    /// Provisional blocks that became recorded in this exchange, by old and new id.
    #[serde(skip_serializing_if = "<[(_, _)]>::is_empty")]
    pub recorded: &'a [(String, String)],
    /// A send of this exchange took the draft: it is the session's now.
    pub submitted: bool,
    /// A prompt this page sent was not taken: the person has the text again.
    pub refused: Option<Refused>,
    /// No connection is up and one should be made.
    pub reconnect: bool,
    /// One-line notification when a session transitions to needing attention.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify: Option<String>,
}

/// A session as it stands now.
#[derive(Serialize)]
pub struct State {
    /// `offline`, `connecting`, `online` or `incompatible`.
    ///
    /// `online` is said only once the owner has greeted this page and sent
    /// the list its `watch` asked for: nothing else means the protocol was
    /// agreed.
    pub connection: &'static str,
    pub selected: Option<String>,
    /// The list, in the order every client shows it. Omitted when unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<Row>>,
    /// Every session the owner's briefs hold, by id: the ones the list
    /// shows, the agents it leaves out, and a session nothing was sent to
    /// yet. Omitted when unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known: Option<Vec<String>>,
    /// Profiles available to create or switch to. Omitted when unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<String>>,
    /// A session was asked for and is not made yet.
    pub creating: bool,
    /// The session shown has said where its records begin and could take a
    /// draft now. Not a transport flag: it says nothing about the socket.
    pub ready: bool,
    /// One line for the person about what just happened, or why not.
    pub notice: Option<String>,
    /// A prompt this page sent that nothing has settled yet, with its text
    /// while it can still be sent again.
    pub pending: Option<PendingOut>,
    /// A prompt whose session left the list before anything settled it.
    /// Nothing of this page can establish whether it arrived, so its text
    /// stays here, where the person can take it, until they put it away.
    pub recovered: Option<Recovered>,
    /// What of the session shown is read, outermost first, bounded.
    /// Omitted when unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<BlockOut>>,
    /// Current conversation zoom level: `story`, `steps`, or `everything`.
    pub zoom: &'static str,
    /// Compact `Glance` + `Runtime` metadata for the selected session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meta: Option<SessionMeta>,
    /// Files loadable as `@MOUNT/PATH` for the active profile. Omitted when unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loadable: Option<Vec<LoadableOut>>,
    /// Recently written prompts across sessions. Omitted when unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recall: Option<Vec<String>>,
    /// Command palette entries derived from [`lh_view::command::COMMANDS`].
    /// Sent on initial sync and omitted afterwards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<CommandOut>>,
    /// What its running turn is doing, where it runs.
    pub phase: Option<PhaseOut>,
    /// A scheduled provider retry, when one is waiting.
    pub retry: Option<RetryOut>,
    /// A session fault the owner reported, if any.
    pub fault: Option<String>,
    /// A queued prompt of this page's withdrawn back to the draft.
    pub withdrawn: Option<Withdrawn>,
    /// What a stop must say to be about this turn and no other.
    pub stop_token: Option<String>,
    /// What a Continue must say to be about the turn the log ended last and
    /// no other, where that turn failed or was stopped, nothing runs, and no
    /// prompt of this page's is in flight.
    pub continue_token: Option<String>,
    /// The call waiting for the person, with everything it would run, or
    /// nothing where the call is not on screen whole.
    pub question: Option<QuestionOut>,
    /// There are records before the window shown.
    pub older: bool,
    /// Load Earlier can make another request within this window's limits.
    pub earlier_ready: bool,
    /// The window shows less than the session holds, by a bound of this
    /// client's.
    pub partial: bool,
    /// The latest completion whose footer this exchange shows.
    pub seen_seq: Option<String>,
    pub seen_block: Option<String>,
    /// When the end in sight will have been there long enough to count, on
    /// the page's own clock, if it is in sight at all.
    pub seen_due: Option<u64>,
}

/// Compact runtime and glance metadata for the selected session.
#[derive(Serialize)]
pub struct SessionMeta {
    pub profile: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_warmth: Option<String>,
    pub can_compact: bool,
    pub pending_settings: bool,
    pub queued: usize,
}

/// A file loadable via `@MOUNT/PATH` in a prompt.
#[derive(Serialize)]
pub struct LoadableOut {
    pub name: String,
    pub about: String,
}

/// One command palette entry sourced from [`lh_view::command::COMMANDS`].
#[derive(Serialize)]
pub struct CommandOut {
    pub name: &'static str,
    pub about: &'static str,
    pub argument: &'static str,
}

/// One session of the list.
#[derive(Serialize)]
pub struct Row {
    /// `ROOT`, or `PARENT/NAME` for an agent.
    pub id: String,
    /// What it is called, or as much of its id as tells it from the others.
    pub name: String,
    /// How far beneath its root it stands.
    pub depth: usize,
    /// Why it is where it is: `asking`, `failed`, `unseen`, `running`, `idle`.
    pub attention: &'static str,
    /// Where it stands and of what, in one line.
    pub summary: String,
}

/// A prompt this page sent, until the owner settles it.
#[derive(Serialize)]
pub struct PendingOut {
    pub session: String,
    /// The text as it was sent: the person has it to send again.
    pub text: String,
    /// Its outcome could not be established: it may be the session's, and
    /// it is the person's to send again under the same key.
    pub uncertain: bool,
}

/// One thing read of the session, as a page places it.
#[derive(Serialize)]
pub struct BlockOut {
    /// The same name for the same thing, whatever else moves.
    pub id: String,
    /// What it is: `you`, `answer`, `call`, `thought`, `failed`, `note`,
    /// `queued`, `work`, `group`, `rewound`, `footer`, `done`.
    pub kind: String,
    /// What it is and what the log recorded of it, in one bounded row: how
    /// a call went, what a list holds. Empty where the block's words are
    /// its own, and then `text` is what it says.
    pub head: String,
    /// What it holds below that: recorded words and facts, the log's own
    /// lines, never wrapped to a terminal's width.
    pub text: String,
    /// 0 at the left edge.
    pub depth: usize,
    /// This action is still in progress.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub active: bool,
}

/// The call a turn waits on, whole, and what answering it means.
#[derive(Serialize, Clone)]
pub struct QuestionOut {
    /// What the answer of this exchange must say: it is about this call in
    /// this session on this connection, and no other.
    pub token: String,
    /// The tool as the model called it.
    pub tool: String,
    /// Its arguments, exactly as they were recorded.
    pub arguments: String,
    /// Why the rules ask.
    pub why: String,
    /// Every input the call would be given, one line each.
    pub loads: String,
}

/// A prompt whose session left the list before anything settled it: it may
/// be the session's, and the person has the text.
#[derive(Serialize, Clone)]
pub struct Recovered {
    /// The session it went to: it may come back to the list, and the text
    /// is still the person's to send as a new prompt.
    pub session: String,
    /// The text, exactly as it was sent.
    pub text: String,
}

/// A prompt of this page's the owner did not take.
#[derive(Serialize, Clone)]
pub struct Refused {
    pub session: String,
    /// The text, for the draft: a refusal returns a prompt to the person.
    pub text: String,
}

/// What a running turn is doing, as worded by the coordinator.
#[derive(Serialize)]
pub struct PhaseOut {
    pub label: String,
    pub active: bool,
}

/// A scheduled provider retry: which attempt and how long until it fires.
#[derive(Serialize)]
pub struct RetryOut {
    pub attempt: u32,
    pub in_ms: u64,
}

/// A queued prompt of this page's that was withdrawn and returned to the draft.
#[derive(Serialize, Clone)]
pub struct Withdrawn {
    pub session: String,
    pub text: String,
}
