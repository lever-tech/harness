//! What a session's owner and its views say to each other.
//!
//! A view is sent records by number, in order, each after it is on disk, and
//! folds them with [`Glance`] and [`Stream`], the code the owner runs, so a
//! view never holds a fact of the session the log does not. A fact of the
//! host, which no record can carry, the owner says in the glance. What is not
//! a record is small and passing: the reply as it streams, a question, the
//! phase.
use crate::{
    record::{Accepted, Record, Seq},
    roster::{Brief, Ended},
};
use lh_core::time::Wall;
use lh_core::tool::Builtin;
use lh_core::{
    argv::Shell,
    conversation::{Message, Role},
    error::Error,
    model::{CacheTtl, Effort},
    policy::Approval,
    record::{Purpose, Switch},
    status::Status,
    text,
    usage::{Usage, UsageTotal},
    value::Load,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::PathBuf,
    sync::Arc,
};

/// More of a reply, as it arrives.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", content = "text", rename_all = "snake_case")]
pub enum Delta {
    Reasoning(String),
    Text(String),
    /// A call's arguments grew; carries the tool name when first observed.
    Call(Option<String>),
}

/// What the owner tells its views and no record holds.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Live {
    Delta(Delta),
    /// Output a broken reply showed is not kept: the retry starts over.
    Dropped,
    /// The user is asked about a call: which rule asks, and every input
    /// the call would be given, frozen.
    Asked {
        call: String,
        why: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        loads: Vec<Load>,
    },
}

/// The version of what goes over a connection: `Up`, `Down` and all they
/// hold. Owner and client must agree on it.
pub const VERSION: u32 = 42;

/// Reserved client id for a parent session submitting prompts to a child agent.
pub const PARENT_CLIENT: &str = "0000000000000000";

/// Whether `client` is a valid external client id: sixteen lowercase hex
/// digits, not all zero (which is reserved for a parent session).
pub fn valid_client(client: &str) -> bool {
    crate::input::valid_client(client) && client != PARENT_CLIENT
}

/// The most bytes of an encoded record.
pub const RECORD_LIMIT: usize = 16 * 1024 * 1024;
/// The most records one backward page read or subscribe catch-up may carry.
pub const PAGE_RECORDS: usize = 128;
/// The byte budget for one backward page read or subscribe catch-up.
pub const PAGE_BYTES: usize = 2 * 1024 * 1024;
/// The most bytes of one line the owner sends, excluding the line feed.
pub const LINE_LIMIT: usize = RECORD_LIMIT + 64 * 1024;
/// The most files a single `Up::Prompt` may name in `load`.
pub const LOAD_LIMIT: usize = 64;
/// The most raw bytes of one file a person uploads: what a prompt is sent
/// with, and what `objects/` keeps of it.
pub const UPLOAD_LIMIT: usize = 8 * 1024 * 1024;

/// The most bytes of a draft: what a person has typed and not sent. It is
/// the most a prompt holds, because a draft is a prompt that nothing has
/// taken, and one over it is refused rather than kept in part.
pub const DRAFT_LIMIT: usize = lh_core::conversation::PROMPT_LIMIT;

/// Maximum UTF-8 bytes of a [`WireError`] code.
pub const ERROR_CODE_LIMIT: usize = 64;
/// Maximum UTF-8 bytes of a [`WireError`] single-line summary.
pub const ERROR_SUMMARY_LIMIT: usize = 512;
/// Maximum UTF-8 bytes of a [`WireError`] optional multi-line detail.
pub const ERROR_DETAIL_LIMIT: usize = 8 * 1024;
/// Maximum number of streamed tool call names retained in [`Stream::calls`].
pub const STREAM_CALLS_LIMIT: usize = lh_core::conversation::CALL_LIMIT;
/// Maximum UTF-8 bytes of one streamed tool call name in [`Stream::calls`].
pub const STREAM_CALL_NAME_LIMIT: usize = 64;

/// A file a person uploaded before a prompt, named by the digest it is
/// stored under rather than sent again: what `Up::Prompt.files` carries.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Attached {
    /// 64 lowercase hex digits: the SHA-256 of its bytes, its name in the
    /// session's `objects/`.
    pub id: String,
    /// The name it was uploaded as, as `lh_core::media::name` has it.
    pub name: String,
}

/// What an uploaded file is for: media the session's profile takes and a
/// prompt carries, or text that follows a prompt's words.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub enum UploadedKind {
    #[serde(rename = "media")]
    Media,
    #[serde(rename = "text")]
    Text,
}

/// A file the owner stored, as the client that uploaded it hears of it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Uploaded {
    /// 64 lowercase hex digits: the SHA-256 of its bytes, its name in the
    /// session's `objects/`.
    pub id: String,
    /// The name it was uploaded as.
    pub name: String,
    pub kind: UploadedKind,
    /// How many bytes its object holds.
    pub bytes: usize,
}

/// A structured, bounded error sent over the protocol wire.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireError {
    pub code: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl WireError {
    /// Builds a bounded wire error, ensuring `summary` is always single-line.
    pub fn new(code: impl AsRef<str>, summary: impl AsRef<str>, detail: Option<&str>) -> Self {
        let code = text::prefix(code.as_ref().trim(), ERROR_CODE_LIMIT).to_owned();
        let single = single_line(summary.as_ref());
        let summary = text::prefix(&single, ERROR_SUMMARY_LIMIT).to_owned();
        let detail = detail
            .map(|text| text::prefix(text, ERROR_DETAIL_LIMIT).to_owned())
            .filter(|text| !text.is_empty() && text != &summary);

        Self {
            code,
            summary,
            detail,
        }
    }

    /// A wire error whose code and summary are the same stable name.
    pub fn code(code: impl AsRef<str>) -> Self {
        Self::new(code.as_ref(), code.as_ref(), None)
    }

    /// Full multi-line detail when present, otherwise the single-line summary.
    pub fn display_detail(&self) -> &str {
        self.detail.as_deref().unwrap_or(&self.summary)
    }
}

/// Keeps the error's name, single-line summary, and full report when richer.
impl From<&Error> for WireError {
    fn from(error: &Error) -> Self {
        let summary = error.to_string();
        let report = error.report(false);
        Self::new(error.name(), &summary, Some(&report))
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary)
    }
}

fn single_line(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines.join(" · ")
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Staged mid-turn settings and compaction waiting for the next step boundary.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PendingGlance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub effort: Option<Option<Effort>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shells: Option<Vec<Shell>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<Switch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub agent_effort: Option<Option<Effort>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_double_option"
    )]
    pub agent_max: Option<Option<u32>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub compact: bool,
}

impl PendingGlance {
    pub fn is_empty(&self) -> bool {
        self.profile.is_none()
            && self.effort.is_none()
            && self.shells.is_none()
            && self.switches.is_empty()
            && self.agent_model.is_none()
            && self.agent_effort.is_none()
            && self.agent_max.is_none()
            && !self.compact
    }
}

/// Authoritative runtime affordances and gauges derived from the owner's
/// `State` and configuration, rather than re-derived by clients.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Runtime {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<Ended>,
    #[serde(default)]
    pub can_continue: bool,
    #[serde(default)]
    pub can_compact: bool,
    /// What the provider last said of its plan's rate windows, where its
    /// record declares where to read them: how much of each window is used,
    /// and when it resets. One past its reset is a view's to drop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<lh_core::limits::Limits>,
    /// Whether `Warm` would be taken now: a prefix to keep, and no turn or
    /// call of the session's own in the way. An owner that predates this
    /// says nothing, which is not the same as "cannot".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_warm: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default)]
    pub defers_settings: bool,
    #[serde(default)]
    pub pending_settings: bool,
    #[serde(default, skip_serializing_if = "PendingGlance::is_empty")]
    pub pending: PendingGlance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efforts: Option<Vec<Effort>>,
    /// The names of the shells whose record takes a target: naming a where
    /// for one of them moves where its commands run, and for any other it
    /// changes nothing. The shells the session runs now, those a staged
    /// change would run included. An owner that predates this says nothing,
    /// which is not the same as "none moves".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving_shells: Option<Vec<String>>,
    /// The model's configuration key, for display, when the owner has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    /// The sub-agent model override in force, by configuration name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_model: Option<String>,
    /// The sub-agent effort override in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_effort: Option<Effort>,
    /// The sub-agent running cap override in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_max: Option<u32>,
    /// The profile's own running cap for sub-agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_max_default: Option<u32>,
}

/// What every version reads of a first message, up or down, whatever else
/// the message holds: a `Hello` only ever gains fields. It is how two of
/// different versions still tell each other so.
#[derive(Deserialize)]
pub struct Greeting {
    #[serde(rename = "type")]
    kind: String,
    pub version: u32,
    #[serde(default)]
    pub build: String,
}

impl Greeting {
    /// The greeting in `line`, if it is a `Hello` of any version.
    pub fn read(line: &[u8]) -> Option<Self> {
        let greeting: Self = serde_json::from_slice(line).ok()?;

        (greeting.kind == "hello").then_some(greeting)
    }
}

/// What a client sends up to the owner of the sessions, over one
/// connection. Nothing is answered unless it says so: what a client asked
/// for shows in the events that come down.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Up {
    /// The first message. `client` is sixteen hex digits the client made
    /// up: who its prompts are from, with their keys. Not all zeros, which
    /// is a parent session.
    Hello {
        version: u32,
        client: String,
        /// A person is at this client: the trees it makes, and the trees it
        /// prompts, wait for that person with what they ask.
        #[serde(default)]
        attended: bool,
        /// Which lh this client starts as the owner when there is none, in
        /// words only it need understand: another lh, or that one replaced,
        /// says something else. An owner that says something else and that
        /// nobody uses leaves instead of answering, and the client starts
        /// its own. Empty from a client that starts none.
        #[serde(default)]
        build: String,
    },
    /// List the sessions: all that are known, then each when it changes.
    Watch,
    /// A new session. `Created` or `Failed` answers by `tag`. An empty
    /// `profile` is the default of the owner's configuration.
    Create {
        tag: u64,
        #[serde(default)]
        profile: String,
        /// The directory on the owner's machine where the profile's
        /// shells run when the session begins: what a relative directory
        /// and the target `$PWD` are read from. Empty is the owner's home.
        #[serde(default)]
        directory: String,
        /// Where each shell runs, as `--shell [NAME=]VALUE` gave it: the
        /// value is the target of the shell `NAME`, or of the profile's
        /// first shell when it names none. The last one of a name wins,
        /// and a profile that has no shell has none to name.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        shells: Vec<(Option<String>, String)>,
        /// The model it runs on, as `--model NAME` gave it: a model of the
        /// owner's configuration, instead of the one `profile` names. Empty
        /// is the profile's own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The effort it begins at: its model's own where the model does not
        /// offer this one, and where none is given.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<Effort>,
        /// Every call is allowed and no rule is consulted in the whole tree.
        #[serde(default)]
        auto: bool,
        /// Whether the session is put away as it begins, so a list leaves
        /// it out until it is brought back.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        archived: bool,
    },
    /// Which profiles a new session can be of. `Profiles` or `Failed`
    /// answers by `tag`.
    Profiles { tag: u64 },
    /// Which models the owner's configuration offers a session to run on:
    /// the names `--model` accepts, in the order the file writes them.
    /// `Models` or `Failed` answers by `tag`.
    Models { tag: u64 },
    /// Follow a session from its head on. When `after` is within the
    /// bounded catch-up window of the log head, `Event::Head` carries the
    /// missed records so a reconnecting client keeps its cache.
    Subscribe {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<Seq>,
    },
    /// Stop following it.
    Leave { session: String },
    /// Up to `limit` records ending at `before`, bounded by [`PAGE_BYTES`].
    /// `Page` or `Failed` answers by `tag`.
    Read {
        tag: u64,
        session: String,
        before: Seq,
        limit: usize,
    },
    /// `key` is the client's own number for the prompt, and only grows:
    /// the same one twice is taken once. `Done` or `Failed` answers by `tag`.
    Prompt {
        tag: u64,
        session: String,
        key: u64,
        text: String,
        /// Files the person sends along, each `MOUNT/PATH` of a mount of
        /// the session's profile, also of one the model does not read.
        /// The text of each follows the prompt's in this order, an empty
        /// line before it, and the session keeps the prompt so. `Failed`
        /// answers a file that cannot be read, and a prompt that is too
        /// long with them: nothing is taken then.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        load: Vec<String>,
        /// Files uploaded before this prompt, each by its digest: the text
        /// of each follows the prompt's words, before the text of `load`,
        /// and media is attached to the prompt. The owner reads them where
        /// it keeps them, so a client sends no byte twice. `Failed` answers
        /// one that is not there, and a prompt that is too long with them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<Attached>,
    },
    /// A file sent before a prompt, stored in the session's `objects/` by
    /// the digest `Attached` names it by. `data` is its bytes, standard
    /// base64; `name` is the base name a person gave it. `Uploaded` or
    /// `Failed` answers by `tag`.
    Upload {
        tag: u64,
        session: String,
        name: String,
        data: String,
    },
    /// The files a person can send along with a prompt in a session of
    /// `profile`. `Loadable` or `Failed` answers by `tag`.
    Loadable { tag: u64, profile: String },
    /// The prompts people wrote before, in any session. `Recall` answers
    /// by `tag`.
    Recall { tag: u64 },
    /// Take queued prompts back.
    Withdraw { session: String, inputs: Vec<u64> },
    /// Interrupt the current step and send queued prompts immediately.
    Steer { session: String },
    /// Stop the session's running turn; when `children` is true, also stop
    /// busy descendants.
    Stop {
        session: String,
        #[serde(default)]
        children: bool,
    },
    /// The answer to the question about `call`. With a decline, `note` is
    /// what the user tells the model instead: it reads the words in the
    /// call's result.
    Answer {
        session: String,
        call: String,
        approval: Approval,
        note: Option<String>,
    },
    /// Go back to the context as it was after record `to`: what is up to
    /// `to` is kept, and a batch of calls `to` is in is kept whole. The
    /// history keeps what came after, and a later rewind can return to it.
    /// `Done` or `Failed` answers by `tag`.
    Rewind { tag: u64, session: String, to: Seq },
    /// Ask for the session's active context at its current log head `base_seq`.
    /// `Context` or `Failed` answers by `tag`.
    Context { tag: u64, session: String },
    /// Replace the session's active context with `entries`, guarded by
    /// `base_seq` so concurrent turns are never overwritten. `Done` or
    /// `Failed` answers by `tag`.
    Edit {
        tag: u64,
        session: String,
        base_seq: Seq,
        entries: Vec<crate::record::Entry>,
    },
    /// Go on with a turn that failed, was stopped or was cut by a restart:
    /// the model is asked again with the context as it is, and no new
    /// message. `Done` or `Failed` answers by `tag`.
    Continue { tag: u64, session: String },
    /// Have the session go on by itself when the limit its last turn failed
    /// on resets, at the `resets_ms` its `Ended` names, or, with `on` false,
    /// no longer. `Done` or `Failed` answers by `tag`.
    Resume { tag: u64, session: String, on: bool },
    /// Change the session's settings; what is absent stays. An empty name
    /// clears it, and the effort `default` leaves the choice to the
    /// provider. Name changes commit immediately; while a request or call is
    /// in flight, other changes apply at the next step before the next request.
    ///
    /// A `profile` is one of `Profiles`, or empty for the default: the
    /// session goes on as the owner's configuration says of that profile
    /// now, with its model, prompts, tools, rules and effort. A `model` is
    /// a name of the owner's configuration, and the session runs the record
    /// it names instead of the one its profile does; empty is the profile's
    /// own again. Only a session a person began can. A `shell` names one of
    /// the session's shells and the words it runs with from now on, read
    /// where the session's shells ran when it began. It is how a person
    /// moves a conversation to another directory, host or container, as far
    /// as the words it is run with say: no other conversation moves with it.
    /// A `switch` turns off for this conversation, or on again, an MCP
    /// server or a profile for agents that its grant holds: no grant
    /// changes, and no other conversation.
    /// `Done` or `Failed` answers by `tag`: no record need follow, where
    /// nothing is different or the turn has yet to end.
    Set {
        tag: u64,
        session: String,
        name: Option<String>,
        effort: Option<Effort>,
        profile: Option<String>,
        /// The model it runs on from now on, by a name of the owner's
        /// configuration: empty goes back to the one its profile names.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_model: Option<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_double_option"
        )]
        agent_effort: Option<Option<Effort>>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "deserialize_double_option"
        )]
        agent_max: Option<Option<u32>>,
        shell: Option<Launch>,
        /// Boxed, so that this message is no larger than its names: what
        /// the wire carries is unchanged.
        switch: Option<Box<Switch>>,
    },
    /// Refresh the context now when idle or in reply backoff, and otherwise
    /// at the next step boundary. `Done` or `Failed` answers by `tag`.
    Compact { tag: u64, session: String },
    /// Send the prefix the next turn would send to the provider, for the
    /// least answer it takes, so that it keeps the prefix: what it metered
    /// is one `attempt` in the log, and no message joins the conversation.
    /// `Done` answers once the exchange is written, and `Failed` a session
    /// at work, one whose conversation has not begun, or a request that did
    /// not reach the provider.
    Warm { tag: u64, session: String },
    /// The end of a turn, the `done` record `seq`, was looked at.
    Seen { session: String, seq: Seq },
    /// Put a session away, with every agent beneath it: out of the list
    /// and marked on disk, where it stays and runs as it did. Only one a
    /// person began. Every list is told the changed Briefs, and `Done` or
    /// `Failed` answers by `tag`.
    Archive { tag: u64, session: String },
    /// Delete a session, with every agent beneath it: out of the list, its
    /// files gone. Only one a person began, and only while nothing runs in
    /// it. `Deleted` tells every list, and `Done` or `Failed` answers by
    /// `tag`; `Done` comes once the files are gone.
    Delete { tag: u64, session: String },
    /// Bring back a session that was put away, by its whole id. Its brief
    /// tells every list, and `Done` or `Failed` answers by `tag`.
    Restore { tag: u64, session: String },
    /// Make a session again beside itself: a new one, begun by a person
    /// whatever `session` is, that holds what `session` holds now, with
    /// every agent beneath it. The two share nothing from then on: no
    /// file, no queue, no turn. A session at work is copied as it is: the
    /// copy is what an owner that died at that moment would have left, and
    /// opens as that does, its turn ended where it was. `Created` answers
    /// by `tag` with the copy's id, or `Failed`.
    Fork {
        tag: u64,
        session: String,
        /// Whether the copy is put away as it is made, so a list leaves it
        /// out until it is brought back.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        archived: bool,
    },
    /// The person did `what` in the client, with `session` on screen: a
    /// command that asks the owner for nothing, a session shown. It
    /// changes nothing and is answered by nothing: the owner keeps it
    /// with what it was asked, as how the person works.
    Did { session: String, what: String },
    /// What the person has typed in `session` and not sent, kept beside the
    /// session so that nothing typed is lost when the client goes: the text,
    /// `caret` in bytes from its beginning, and `from`, the revision of the
    /// draft this text was written from. The owner takes a save only from the
    /// draft it holds, and keeps it under the next revision; one written from
    /// another draft is answered by [`Down::DraftConflict`], so that two
    /// connections typing at once join their texts rather than replace one
    /// another. A draft longer than [`DRAFT_LIMIT`] is refused, and `Failed`
    /// answers one by `tag`; one that is taken is answered by the `draft` that
    /// every client following the session is told, this one included.
    Draft {
        tag: u64,
        session: String,
        text: String,
        caret: usize,
        from: u64,
    },
    /// `text` was dropped from the draft of `session` before it was sent,
    /// and kept with the prompts written before: one nobody sent, which
    /// `Recall` lists so that it can be taken again. It changes nothing of
    /// the session, and is answered by nothing.
    Unsent { session: String, text: String },
}

/// What comes down to a client.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub enum Down {
    /// The answer to `Hello`. A client of another version leaves.
    Hello {
        version: u32,
        /// The configuration file path the owner is running with, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<String>,
    },
    /// Sessions that are new to the list, or changed.
    Briefs {
        briefs: Vec<Brief>,
    },
    /// A session began waiting on an approval (`Some`), or is no longer (`None`).
    /// Sent to watchers so ancestors can review and answer descendants' requests.
    Asked {
        session: String,
        asked: Option<Asked>,
    },
    /// Sessions that left the list because they were deleted: the root and
    /// every session of its tree the owner knew. `Done` says the files are
    /// gone; `Failed` says what is left for the next start.
    Deleted {
        sessions: Vec<String>,
    },
    Created {
        tag: u64,
        session: String,
    },
    /// The profiles the owner's configuration lists, as it is now. The
    /// first is the one a session without a named profile gets, if there
    /// is such a one; the rest are in the order they are written in.
    Profiles {
        tag: u64,
        profiles: Vec<Offer>,
    },
    /// The models the owner's configuration offers, by the names `--model`
    /// accepts, in the order the file writes them.
    Models {
        tag: u64,
        models: Vec<String>,
    },
    /// The files of the profile's mounts, by mount and then by name.
    Loadable {
        tag: u64,
        files: Vec<Loadable>,
    },
    /// The prompts written before, the newest first, each once: as many as
    /// it gives at a time. None where it kept none.
    Recall {
        tag: u64,
        prompts: Vec<Recalled>,
    },
    /// What was asked with `tag` is done, where nothing more is to say.
    Done {
        tag: u64,
    },
    /// What was asked with `tag` could not be done.
    Failed {
        tag: u64,
        error: WireError,
    },
    /// Something happened in a session the client follows.
    Event {
        session: String,
        event: Event,
    },
    /// The file `Up::Upload` sent is stored, as `Uploaded` says.
    Uploaded {
        tag: u64,
        session: String,
        file: Uploaded,
    },
    /// The active context of `session` at log head `base_seq`.
    Context {
        tag: u64,
        session: String,
        base_seq: Seq,
        slots: Vec<(crate::record::Source, Message)>,
    },
    /// Records of a session, from `from` on.
    Page {
        tag: u64,
        session: String,
        from: Seq,
        records: Vec<Arc<Record>>,
    },
    /// The save was written from a draft the owner does not hold: here is the
    /// one it holds, text and caret, at its revision. Nothing was replaced:
    /// what the client sent is the person's still, and it is joined with this
    /// rather than written over it, then saved again from this revision.
    DraftConflict {
        session: String,
        text: String,
        caret: usize,
        revision: u64,
    },
}

/// A profile a new session can be of, and what a session of it starts
/// with: the same efforts, context window and shells its `Runtime` and its
/// first records will state, so a client can offer them before the session
/// exists.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    pub name: String,
    /// The efforts a session of it can run at, in picker order: empty where
    /// its model takes none, and unknown where the profile cannot be read
    /// now, which making a session of it says why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efforts: Option<Vec<Effort>>,
    /// The effort it runs at where none is chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// What its context gauge counts against, as `Runtime::context_tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// The names of the shells a session of it runs its commands through, in
    /// the profile's order: what a `shell` command names, before there is a
    /// session whose shells to name. Empty where the profile has none, or is
    /// not read now.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shells: Vec<String>,
    /// Those of its shells whose record takes a target, as
    /// [`Runtime::moving_shells`]: naming a where for any other changes
    /// nothing. An owner that predates this says nothing of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moving_shells: Option<Vec<String>>,
}

impl Offer {
    /// A profile known by its name alone.
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            efforts: None,
            effort: None,
            context_tokens: None,
            shells: Vec::new(),
            moving_shells: None,
        }
    }
}

/// A prompt written before, as `Recall` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Recalled {
    pub text: String,
    /// It was dropped from a draft and never sent: the person wrote it and
    /// nothing took it, which a list says so that the two are told apart.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unsent: bool,
}

impl Recalled {
    /// A prompt a session took.
    pub fn sent(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            unsent: false,
        }
    }
}

/// A file a person can send along with a prompt.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Loadable {
    /// As `load` names it: `MOUNT/PATH`.
    pub name: String,
    /// What the file says it is for, when it says: a skill's description.
    pub about: String,
}

impl Loadable {
    /// What a file mention in a prompt begins with.
    pub const SIGIL: char = '@';

    /// Whether a prompt can spell it as `@MOUNT/PATH`: a name with no space
    /// ends where the space is.
    pub fn spelled(&self) -> bool {
        !self.name.contains(char::is_whitespace)
    }

    /// The files `draft` mentions as `@MOUNT/PATH`, each once, in its order.
    pub fn mentioned(draft: &str, files: &[Self]) -> Vec<String> {
        let listed = |name: &&str| files.iter().any(|file| file.name == **name);
        let mut names: Vec<String> = Vec::new();

        for word in draft.split_whitespace() {
            let Some(name) = word.strip_prefix(Self::SIGIL) else {
                continue;
            };

            // A sentence may end at a mention.
            let bare = name.trim_end_matches(|ch: char| ch.is_ascii_punctuation());

            if let Some(name) = [name, bare].into_iter().find(listed)
                && !names.iter().any(|known| known == name)
            {
                names.push(name.into());
            }
        }
        names
    }
}

/// What a view is told.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Event {
    /// Where a subscription begins: records from `next` on will follow, and
    /// `glance` is the session as of the record before. When the subscriber
    /// passed `after` within the bounded catch-up window, `catchup` carries
    /// the missed records `after..next`.
    Head {
        next: Seq,
        glance: Box<Glance>,
        status: Option<Status>,
        runtime: Runtime,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        catchup: Vec<Arc<Record>>,
    },
    Record {
        seq: Seq,
        record: Arc<Record>,
    },
    Live(Live),
    /// The turn's phase or runtime affordances changed. A view counts the
    /// time on from here.
    Status {
        status: Option<Status>,
        runtime: Runtime,
    },
    /// The draft of the session: what the person has typed in it and not
    /// sent, told to a client that begins to follow the session, and to
    /// every client following it whenever it changes. `by` is the client
    /// whose save it is, empty where the owner does not know which one wrote
    /// it (a draft kept from before it started): a client reads its own
    /// `by` as the answer to its save, and another one's as a draft it may
    /// take only where nothing of its own is unsaved.
    Draft {
        text: String,
        caret: usize,
        revision: u64,
        by: String,
    },
    /// The session stopped on an error it could not explain or write.
    Fault(WireError),
}

/// One of a session's shells, and the words it is to run with: none, for
/// the words it runs with now.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub name: String,
    pub words: Vec<String>,
}

/// What the last request that measured the context found of the provider's
/// cache. The counts are the provider's; why it found nothing is lh's own
/// reading of its records, and says nothing beyond them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "what", rename_all = "snake_case")]
pub enum CacheOutcome {
    /// The provider served some of the prompt from what it kept.
    Hit,
    /// It served none of it and wrote the prefix anew, so the next request
    /// finds one it keeps, however it got there.
    Wrote,
    /// It served none and kept none, after what is sent was made anew between
    /// this request and the last one that measured it: an edit, a rewind, a
    /// new frame, or a prompt that came back shorter.
    Rebuilt,
    /// It served none and kept none, and lh's own countdown for the previous
    /// request had run out before this one began.
    Lapsed,
    /// It served none and kept none, with a request before it that measured
    /// the cache and no record lh holds saying why: the provider let go of it
    /// early, or keys the same prefix in a way lh cannot see.
    Unexplained,
    /// Nothing says: the provider counts no cache at all, or no request
    /// measured one before this one, which is no loss but a cold start.
    Unknown,
}

/// A session at a glance: what a view shows of it besides its history, and
/// cannot work out from a window of the log.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Glance {
    pub name: Option<String>,
    /// How the first prompt a turn took begins, of those with text: see
    /// [`crate::roster::opening`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    pub profile: String,
    pub model: String,
    pub effort: Option<Effort>,
    /// The shells, and what the commands of each run through.
    pub shells: Vec<Shell>,
    /// The home directory of the host those shells run on, which a view shows
    /// as `~` where a directory lies under it. No view can read it: the host
    /// says it, and the one that names none says so with none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home: Option<PathBuf>,
    /// What the grant holds that a conversation may be without, by the
    /// tool it is of: the servers of `mcp`, the profiles of `agent`.
    pub held: BTreeMap<Builtin, Vec<String>>,
    /// Those of them the person turned off for this conversation.
    pub off: BTreeMap<Builtin, BTreeSet<String>>,
    /// Prompts no turn has taken yet.
    pub queue: Vec<Accepted>,
    pub turns: u64,
    /// When it last took a prompt, or began or ended a turn.
    pub active_ms: Wall,
    pub usage: UsageTotal,
    /// What the provider counted for the context, until it is made anew.
    pub measured: Option<Usage>,
    /// When the request that counted it began, on the wall, and what the same
    /// prompt costs with none of it cached, where the rates say. A provider
    /// counts a cache from when it received the prefix, not from when it
    /// answered, so the end of an exchange has already spent some of its
    /// lifetime: `Attempt::ms` is the request's own duration, and the start
    /// is the recorded end less it.
    pub measured_ms: Wall,
    pub cold_usd: Option<f64>,
    /// What that request found of the provider's cache, read from the counts
    /// it reported and from the records since the one before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_outcome: Option<CacheOutcome>,
    /// How long the provider keeps a prompt it has seen, where the model's
    /// record says: with the two above, whether the next request finds
    /// this one, and what it costs if not.
    pub cache_ttl: Option<CacheTtl>,
}

impl Glance {
    pub fn of<'a>(records: impl IntoIterator<Item = &'a Record>) -> Self {
        let mut glance = Self::default();

        for record in records {
            glance.apply(record);
        }
        glance
    }

    /// Takes a record the owner wrote: it is valid, so nothing is checked.
    pub fn apply(&mut self, record: &Record) {
        match record {
            Record::Frame(frame) => {
                self.model = frame.model.clone();
                self.cache_ttl = frame.cache_ttl;
                self.forget();
            }

            Record::Settings(settings) => {
                self.name = settings.name.clone();
                self.profile = settings.profile.clone();
                self.effort = settings.effort;

                if let Some(shells) = &settings.shells {
                    self.shells.clone_from(shells);
                }
                self.off.clone_from(&settings.off);
            }

            Record::Grant(grant) => {
                for tool in Builtin::ALL {
                    let held = grant.held(tool);
                    let held = held.into_iter().map(str::to_owned).collect();

                    self.held.insert(tool, held);
                }
            }

            Record::Session(header) => {
                self.active_ms = header.created_ms;
                self.shells.clone_from(&header.shells);
            }

            Record::Input(input) => {
                self.active_ms = input.at_ms;
                self.queue.push(input.clone());
            }
            Record::Withdrawn { inputs } => {
                self.queue.retain(|input| !inputs.contains(&input.id));
            }
            Record::Message {
                input: Some(taken), ..
            } => {
                let prompt = self.queue.iter().find(|input| input.id == *taken);

                // A prompt given back before a turn took it says nothing.
                if self.opening.is_none()
                    && let Some(prompt) = prompt
                {
                    let written = Message::written(&prompt.text, prompt.own);

                    self.opening = crate::roster::opening(written)
                        .or_else(|| crate::roster::opening_files(&prompt.files))
                        .or_else(|| crate::roster::opening(&prompt.text));
                }
                self.queue.retain(|input| input.id != *taken);
            }

            Record::Started { turn, at_ms } => {
                self.turns = *turn;
                self.active_ms = *at_ms;
            }
            Record::Done(done) => self.active_ms = done.timing.ended_unix_ms,

            Record::Attempt(attempt) => {
                self.usage.count(attempt);

                if let Some(usage) = &attempt.usage
                    && attempt.error.is_none()
                    && attempt.purpose != Purpose::Summary
                {
                    // An attempt of a log that does not say when it ended began
                    // at no time, which measures nothing.
                    let ended = attempt.ended_unix_ms.unwrap_or_default();
                    let started = ended.before(attempt.ms);

                    self.cache_outcome = Some(self.read(usage, started));
                    self.measured = attempt.usage;
                    self.measured_ms = started;
                    self.cold_usd = attempt.cold_usd_estimate;
                }
            }

            Record::Edit(edit) => {
                if let Some(frame) = &edit.frame {
                    self.model = frame.model.clone();
                    self.cache_ttl = frame.cache_ttl;
                }
                self.forget();
            }
            Record::Rewind { .. } => self.forget(),

            _ => {}
        }
    }

    /// Whether the context was made anew: the count it was measured at, and
    /// what the provider served of it, are neither of them the next request's.
    fn forget(&mut self) {
        self.measured = None;
        self.cache_outcome = None;
    }

    /// What a request that measured the context found of the provider's
    /// cache: the counts it reported, and what the records since the last
    /// such request say of the prompt this one sent.
    fn read(&self, usage: &Usage, started: Wall) -> CacheOutcome {
        let (read, wrote) = (usage.cached_tokens, usage.cache_write_tokens);

        // A wire that counts no cache at all says nothing either way.
        if read.is_none() && wrote.is_none() {
            return CacheOutcome::Unknown;
        }

        if read.unwrap_or(0) > 0 {
            return CacheOutcome::Hit;
        }
        if wrote.unwrap_or(0) > 0 {
            return CacheOutcome::Wrote;
        }

        // Nothing measured this session's cache before this request: there was
        // nothing here for it to fall out of. A wire that keeps a prefix
        // without counting writes leaves the next request a warm one whether
        // it says so or not, and lh cannot see which.
        if self.measured_ms == Wall::default() {
            return CacheOutcome::Unknown;
        }

        // A rebuild is what lh's own records say for certain, and a lapse is
        // only its countdown: a request that came after both is rebuilt.
        let rebuilt = self.rebuilt(usage);

        match (rebuilt, !rebuilt && self.lapsed(started)) {
            (true, _) => CacheOutcome::Rebuilt,
            (false, true) => CacheOutcome::Lapsed,
            (false, false) => CacheOutcome::Unexplained,
        }
    }

    /// Whether what the context sends was made anew since the last request
    /// that measured it: each record that does it lets go of the measurement,
    /// and a prompt that came back shorter is the same thing in the count. A
    /// request that measured none was let go of, the session having measured
    /// one: see [`Self::read`].
    fn rebuilt(&self, usage: &Usage) -> bool {
        match self.measured {
            Some(measured) => usage.prompt_tokens < measured.prompt_tokens,
            None => true,
        }
    }

    /// Whether lh's own countdown for the last request that measured the
    /// context had run out before this one began.
    fn lapsed(&self, started: Wall) -> bool {
        if self.measured_ms == Wall::default() {
            return false;
        }

        let Some(ttl) = self.cache_ttl else {
            return false;
        };

        started >= self.measured_ms.after(ttl.millis())
    }
}

/// The reply that is arriving: what the model has sent of a message that is
/// no record yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stream {
    pub reasoning: String,
    pub text: String,
    /// The arguments of a call are arriving.
    pub calling: bool,
    /// Tool names observed in arriving calls, in order, bounded by [`STREAM_CALLS_LIMIT`].
    pub calls: Vec<String>,
}

impl Stream {
    pub fn is_empty(&self) -> bool {
        self.reasoning.is_empty() && self.text.is_empty() && !self.calling && self.calls.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn live(&mut self, live: &Live) {
        match live {
            Live::Delta(Delta::Reasoning(more)) => self.reasoning.push_str(more),
            Live::Delta(Delta::Text(more)) => self.text.push_str(more),
            Live::Delta(Delta::Call(name)) => {
                self.calling = true;

                if let Some(name) = name {
                    let trimmed = name.trim();

                    if !trimmed.is_empty() && self.calls.len() < STREAM_CALLS_LIMIT {
                        let bounded = text::prefix(trimmed, STREAM_CALL_NAME_LIMIT).to_owned();
                        self.calls.push(bounded);
                    }
                }
            }
            Live::Dropped => self.clear(),
            Live::Asked { .. } => {}
        }
    }

    /// The reply became a record, the context was edited, or the turn ended without one.
    pub fn record(&mut self, record: &Record) {
        let over = match record {
            Record::Message { message, .. } => message.role() == Role::Assistant,
            Record::Done(_) | Record::Edit(_) => true,
            _ => false,
        };

        if over {
            self.clear();
        }
    }

    /// What tells a view that joins now all of it.
    pub fn events(&self) -> Vec<Live> {
        let mut events = Vec::new();

        if !self.reasoning.is_empty() {
            events.push(Live::Delta(Delta::Reasoning(self.reasoning.clone())));
        }
        if !self.text.is_empty() {
            events.push(Live::Delta(Delta::Text(self.text.clone())));
        }
        if !self.calls.is_empty() {
            for name in &self.calls {
                events.push(Live::Delta(Delta::Call(Some(name.clone()))));
            }
        } else if self.calling {
            events.push(Live::Delta(Delta::Call(None)));
        }
        events
    }
}

/// The user is asked whether a call may run: which rule asks, and every
/// input the call would be given, frozen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub call: String,
    pub why: String,
    pub loads: Vec<lh_core::value::Load>,
}

/// A waiting approval carried over the wire to watchers, whole enough to
/// review and answer from any ancestor session without subscribing.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    pub call: lh_core::conversation::Call,
    pub why: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loads: Vec<lh_core::value::Load>,
}
