//! What one exchange answers: the lines to send, and the state to render.
//!
//! Every field is a value the coordinator worked out from the owner's own
//! lines. A page adds no state of its own to this and invents nothing: it
//! words, places and styles what is here. Integer identifiers are strings
//! on the way out, because a page's numbers are not this one's.
use serde::Serialize;

/// One answer of the coordinator: what to send, what to show.
#[derive(Serialize)]
pub struct Answer {
    /// Lines of the owner's to send up, in order, each without a line feed.
    pub up: Vec<String>,
    pub state: State,
    /// Provisional blocks that became recorded in this exchange, by old and new id.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recorded: Vec<(String, String)>,
    /// A send of this exchange took the draft: it is the session's now.
    pub submitted: bool,
    /// A prompt this page sent was not taken: the person has the text again.
    pub refused: Option<Refused>,
    /// No connection is up and one should be made.
    pub reconnect: bool,
    /// What to tell the person who is elsewhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify: Option<RingOut>,
    /// A prompt of this page's given back to the draft: something of it was
    /// asked for again, and it is not lost by leaving it unsaid.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned: Option<Returned>,
    /// What a command the person ran asks of them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
    /// Text for the draft, at its caret.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insert: Option<String>,
    /// The drafts the owner holds, as they changed: one per session, this
    /// page's own save answered as much as another connection's.
    pub drafts: Vec<DraftOut>,
    /// The owner's drafts where this page's save was written from another
    /// one.
    pub conflicts: Vec<ConflictOut>,
    /// The sessions whose saves the owner did not keep.
    pub draft_failed: Vec<String>,
    /// This page's own number for the file it is to upload for
    /// [`Action::StartUpload`](crate::action::Action::StartUpload): the page
    /// sends the bytes under it, and the owner answers them by it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload_tag: Option<u64>,
}

/// One ring. `session` is the one it is about: absent where it is several.
#[derive(Clone, Serialize)]
pub struct RingOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    pub title: String,
    pub body: String,
}

/// A plan's rate windows as the header says them: `5h 37% · 7d 12%`, and the
/// palette word that says how near the limit they are.
#[derive(Serialize)]
pub struct LimitsOut {
    pub text: String,
    /// `muted`, `ask` near the limit, or `fault` at it.
    pub level: &'static str,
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
    /// The palette commands that cannot act now, exactly as `commands()`
    /// names them: for the session shown, or for the one the next send
    /// makes where none is. A fact not yet stated names nothing here, and
    /// the page offers the command as it always did.
    pub inert: Vec<String>,
    /// Loadable `@` files for the selected session's profile; omitted when
    /// unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loadable: Option<Vec<FileOut>>,
    /// The profile's files were read: with an empty `loadable`, it has none,
    /// rather than not having been asked yet.
    pub loadable_known: bool,
    /// A session was asked for and is not made yet.
    pub creating: bool,
    /// The session shown has said where its records begin and could take a
    /// draft now. Not a transport flag: it says nothing about the socket.
    pub ready: bool,
    /// The session shown has said nothing: the window it draws begins where
    /// the log does, and no turn has begun in it. Not the same as no block
    /// being drawn — a head whose records have not arrived draws none, and a
    /// log gone back before its first turn draws none — so it is the log that
    /// says it, and the page takes it with what it has drawn.
    pub blank: bool,
    /// One line for the person about what just happened, or why not, and how
    /// it reads.
    pub notice: Option<NoticeOut>,
    /// The notices said, the oldest first, bounded: what is read again on
    /// demand. Omitted when unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notices: Option<Vec<NoticeOut>>,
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
    /// What the session shown runs on, has spent and holds, in one line.
    pub meta: Option<String>,
    /// When the page is to look again on its own clock, because a word of
    /// that line changes then and nothing of the owner's will say so: a
    /// countdown turning its minute, the end of the countdown a miss was
    /// measured at, or a plan's window resetting. The same instant shape as
    /// `seen_due`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due: Option<u64>,
    /// The prompts of the transcript whose going back changes something, by
    /// the name of their block: the rows that draw the way back to the point
    /// before them. Omitted when there are none, which is no row at all.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rewindable: Vec<String>,
    /// How much of the log the transcript shows: `story`, `steps` or
    /// `everything`, because nothing of the line above is a page's to parse.
    pub zoom: &'static str,
    /// How full the context window is, in hundredths, where the owner has
    /// said both how much is used and how much it holds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_percent: Option<u8>,
    /// How full the context is, in the terminal's words (`76k/200k`), where
    /// the session shown has said: what the bar draws, as numbers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// How much of the plan's rate windows is used, where its provider says:
    /// the words a border says, and how loud they are.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits: Option<LimitsOut>,
    /// What its running turn is doing, where it runs.
    pub phase: Option<PhaseOut>,
    /// A scheduled provider retry, when one is waiting.
    pub retry: Option<RetryOut>,
    /// A session fault the owner reported, if any.
    pub fault: Option<String>,
    /// What the session shown is set to now and what is staged for its next
    /// request, where one is shown: the composer's own controls, with no line
    /// of [`State::meta`] to parse.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings: Option<SettingsOut>,
    /// Files the session shown has uploaded and a prompt of the person's may
    /// name, in the order they arrived.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentOut>,
    /// A file of the session shown is still arriving: its prompt waits.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub uploading: bool,
    /// What a stop must say to be about this turn and no other.
    pub stop_token: Option<String>,
    /// Whether nothing typed would go on with the turn the log ended last:
    /// the session is idle, it waits on the model, and no prompt of this
    /// page's is in flight. An empty send is the one way to say it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub can_continue: bool,
    /// The call waiting for the person, with everything it would run, or
    /// nothing where the call is not on screen whole.
    pub question: Option<QuestionOut>,
    /// Whether a queued prompt can be steered into the running turn now.
    /// Recomputed on every exchange; lags the owner by one round trip; owner
    /// ignores when queue is empty.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub can_steer: bool,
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

/// One thing the status slot said, as a page reads it.
#[derive(Serialize)]
pub struct NoticeOut {
    /// What it says, in one line.
    pub text: String,
    /// `info` or `problem`: a problem reads in the theme's fault.
    pub severity: &'static str,
    /// The number of the saying, counting up: the page times the notice it is
    /// showing, and starts again where this is another.
    pub id: u64,
    /// When it was said, on the wall: `hh:mm:ss`, as the terminal's help reads
    /// a notice's second, and empty where the client has not been told the
    /// time.
    pub at: String,
    /// How long it stands from the moment the page reads it, said of the
    /// notice standing and of no row of the log.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_ms: Option<u64>,
}

/// What a command needs before it runs: text, or one of its choices.
#[derive(Clone, Serialize)]
pub struct Ask {
    pub name: &'static str,
    /// A text field, with what it holds to begin with.
    pub text: Option<String>,
    /// Each as its label and the value the command runs with.
    pub choices: Vec<(String, String)>,
    /// What to write, said by an ask whose field begins empty and offers
    /// nothing to choose from. The page holds it there until something is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<&'static str>,
    /// The value of the choice to open on, where the list says one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now: Option<String>,
}

/// One session of the list.
#[derive(Serialize)]
pub struct Row {
    /// `ROOT`, or `PARENT/NAME` for an agent.
    pub id: String,
    /// What it is called, or as much of its id as tells it from the others.
    pub name: String,
    /// How its first prompt begins, which a page may call it by instead: empty
    /// until there is one, and as bounded as the roster's own label.
    #[serde(default)]
    pub opening: String,
    /// How far beneath its root it stands.
    pub depth: usize,
    /// Why it is where it is: `asking`, `failed`, `unseen`, `running`, `idle`.
    pub attention: &'static str,
    /// Where it stands and of what, in one line: `state · detail`.
    pub summary: String,
    /// Of what: the call it runs or asks about, what failed, or how its last
    /// answer begins. Empty when there is nothing to say.
    pub detail: String,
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
    /// `queued`, `work`, or nothing where the block is a turn's own line.
    pub kind: String,
    /// What it is and what the log recorded of it, in one bounded row: how
    /// a call went, what a list holds. Empty where the block's words are
    /// its own, and then `text` is what it says.
    pub head: String,
    /// What it holds below that: recorded words and facts, the log's own
    /// lines, never wrapped to a terminal's width.
    pub text: String,
    /// What it was asked for is in `text` already, because the head the log
    /// bounded could not hold it: a page needs to say it once, not under the
    /// head. Left out when it is not.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub carried: bool,
    /// 0 at the left edge.
    pub depth: usize,
    /// Its work is not done: a light crosses its words, and holds at their
    /// front while they are still being written. Left out when nothing of it
    /// is coming.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub active: bool,
    /// Its head's words are still being written, so a page draws the row up to
    /// the front of them a character at a time and holds the light there. Only
    /// a thought's head arrives that way. Left out when the head is whole.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub writing: bool,
    /// What it holds shows now: a leaf's text, or a group's children.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub open: bool,
    /// What it holds is other blocks rather than lines of its own.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub group: bool,
    /// How it stands, where a surface marks it: `fault` where a call ended
    /// other than cleanly or a turn failed, `ask` where a call waits for the
    /// person. Empty where it says nothing of the sort, and left out then.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub tone: String,
    /// The bytes it holds that a person may open whole, from the session's
    /// store: `object/<session>/<sha256>` on the server the page came from.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<HeldOut>,
}

/// A file a block holds, as the session's store names it.
#[derive(Clone, Debug, Serialize)]
pub struct HeldOut {
    /// Its name in the store: 64 lowercase hex digits.
    pub sha256: String,
    pub bytes: u64,
    /// Its media type, where one was recognised or declared.
    #[serde(rename = "type", skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// What the person called it, or what it is: `output` for what a call
    /// wrote.
    pub name: String,
    /// Zero, and left out, where it has no pixels.
    #[serde(skip_serializing_if = "is_zero")]
    pub width: u32,
    #[serde(skip_serializing_if = "is_zero")]
    pub height: u32,
}

fn is_zero(number: &u32) -> bool {
    *number == 0
}

/// One setting of the session shown: what it is now, and what is staged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingOut {
    /// The value in force, where the session has said one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub now: Option<String>,
    /// The value a mid-turn change staged for its next request, where it
    /// differs from `now`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// What the session shown is set to, as its own words: the composer's
/// controls, without a line of [`State::meta`] to parse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingsOut {
    pub profile: SettingOut,
    pub effort: SettingOut,
    /// Every effort the session can run at, in picker order, each as
    /// [`Effort::parse`](lh_core::model::Effort::parse) takes it.
    pub efforts: Vec<String>,
    /// Every shell of the session, in its own order: where its commands run
    /// now, and where a staged change will run them. Empty of a session not
    /// made yet, whose shells are its profile's and nothing's to change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shells: Vec<ShellOut>,
}

/// One shell of the session shown: the tool its commands are a call of, and
/// what they run through now and next, in the same shape as every other
/// setting. The words are the terminal's: the program, its directory, and
/// stdin where it reads them there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellOut {
    pub name: String,
    /// Whether naming a `where` changes where this shell runs: its record
    /// takes a target. True where that is not known yet.
    pub moves: bool,
    #[serde(flatten)]
    pub runs: SettingOut,
}

/// One file the session shown holds for a prompt of the person's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttachmentOut {
    /// Client-local monotonic slot so duplicate picks detach independently.
    pub slot: u64,
    /// 64 lowercase hex digits: the digest the prompt names it by.
    pub id: String,
    /// The name it was uploaded as.
    pub name: String,
    /// What it is for: `media`, which the prompt carries, or `text`, which
    /// follows the prompt's words.
    pub kind: &'static str,
    /// How many bytes its object holds.
    pub bytes: usize,
}

/// The call a turn waits on, whole, and what answering it means.
#[derive(Serialize, Clone)]
pub struct QuestionOut {
    /// What the answer of this exchange must say: it is about this call in
    /// this session on this connection, and no other.
    pub token: String,
    /// The session whose call waits for approval (the selected session or a
    /// descendant beneath it).
    pub session: String,
    /// Relative child path beneath the selected session, or `None` when the
    /// selected session itself is asking.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Total unanswered approvals queued in this subtree when more than one
    /// waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued: Option<usize>,
    /// One-based position in the approval queue, present iff `queued` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// The tool as the model called it.
    pub tool: String,
    /// What the call acts on, as the terminal asks it: a shell's command
    /// whole, an MCP server's tool, a child's task. A call no tool can read
    /// is its arguments as recorded.
    pub call: String,
    /// What it asks beside that, in one line: what it reads, where its
    /// output goes, its timeout. Empty when it asks nothing more.
    pub asks: String,
    /// Why the rules ask.
    pub why: String,
    /// Every input the call would be given, one line each.
    pub loads: String,
}

/// One file a prompt can send along, named as a mention names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileOut {
    /// As `@` names it: `MOUNT/PATH` of the profile's mounts.
    pub name: String,
    /// One line of what it is, where the profile says.
    pub about: String,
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

/// The draft the owner holds, as the page reads it.
#[derive(Serialize, Clone)]
pub struct DraftOut {
    pub session: String,
    pub text: String,
    /// Where the caret was left, in the units the page counts: the same ones
    /// it sent.
    pub caret: usize,
    /// The draft's revision: what a save of it is written from.
    pub revision: u64,
    /// Whether this page's own save is what came back. Its own answer says
    /// what the owner holds and is no draft to take.
    pub own: bool,
}

/// The draft the owner holds where a save was written from another one:
/// nothing was replaced, and the page joins its text after this.
#[derive(Serialize, Clone)]
pub struct ConflictOut {
    pub session: String,
    pub text: String,
    /// Where the caret was left, in the units the page counts.
    pub caret: usize,
    pub revision: u64,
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

/// A prompt of this page's that was given back to the draft, and why: a
/// queued prompt withdrawn, one the owner would not take, or a prompt a
/// rewind took out of the transcript.
#[derive(Clone, Serialize)]
pub struct Returned {
    pub session: String,
    pub text: String,
    /// `withdrawn`, `not sent` or `rewound`, whose text is empty where the
    /// session went to no prompt: text given back unsent is added
    /// below what is already written and said so there, and a prompt the
    /// session went back before is in recall where a draft is begun and the
    /// owner's recall holds it.
    pub why: &'static str,
    /// Whether the recall the owner last sent holds this text, where that
    /// decides anything: a prompt the session went back before is in recall
    /// only where it is, and what is past that window is nowhere else, so it
    /// is added to the draft rather than said to be somewhere it is not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recalled: Option<bool>,
}
