//! What a session's owner tells its views, and what a view makes of it.
//!
//! A view is sent records by number, in order, each after it is on disk. It
//! folds them with [`History`] and [`Glance`], the code the owner runs, so a
//! view never holds a fact the log does not. What is not a record is small
//! and passing: the reply as it streams, a question, the phase.
use crate::{
    history::History,
    machine::{Delta, Live},
    record::{Accepted, Record, Seq},
    roster::{Brief, Ended},
};
use lh_core::{
    argv::Shell,
    conversation::Role,
    error::Error,
    model::{CacheTtl, Effort},
    policy::Approval,
    record::{Purpose, Switch},
    status::{Phase, Status},
    text,
    usage::{Usage, UsageTotal},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    sync::Arc,
};

/// The version of what goes over a connection: `Up`, `Down` and all they
/// hold. Owner and client must agree on it.
pub const VERSION: u32 = 21;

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

/// Maximum UTF-8 bytes of a [`WireError`] code.
pub const ERROR_CODE_LIMIT: usize = 64;
/// Maximum UTF-8 bytes of a [`WireError`] single-line summary.
pub const ERROR_SUMMARY_LIMIT: usize = 512;
/// Maximum UTF-8 bytes of a [`WireError`] optional multi-line detail.
pub const ERROR_DETAIL_LIMIT: usize = 8 * 1024;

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

    /// Constructs a bounded wire error from an [`Error`], keeping its name,
    /// single-line summary, and full multi-line report when richer.
    pub fn from_error(error: &Error) -> Self {
        let summary = error.to_string();
        let report = error.report(false);
        Self::new(error.name(), &summary, Some(&report))
    }

    /// Full multi-line detail when present, otherwise the single-line summary.
    pub fn display_detail(&self) -> &str {
        self.detail.as_deref().unwrap_or(&self.summary)
    }
}

impl From<&Error> for WireError {
    fn from(error: &Error) -> Self {
        Self::from_error(error)
    }
}

impl From<Error> for WireError {
    fn from(error: Error) -> Self {
        Self::from_error(&error)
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

/// Authoritative runtime affordances and gauges derived from the owner's
/// `State` and configuration, rather than re-derived by clients.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Runtime {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<Ended>,
    #[serde(default)]
    pub can_continue: bool,
    #[serde(default)]
    pub can_compact: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default)]
    pub pending_settings: bool,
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
        /// Every call is allowed and no rule is consulted in the whole tree.
        #[serde(default)]
        auto: bool,
    },
    /// Which profiles a new session can be of. `Profiles` or `Failed`
    /// answers by `tag`.
    Profiles {
        tag: u64,
    },
    /// Follow a session from its head on. When `after` is within the
    /// bounded catch-up window of the log head, `Event::Head` carries the
    /// missed records so a reconnecting client keeps its cache.
    Subscribe {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<Seq>,
    },
    /// Stop following it.
    Leave {
        session: String,
    },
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
    },
    /// The files a person can send along with a prompt in a session of
    /// `profile`. `Loadable` or `Failed` answers by `tag`.
    Loadable {
        tag: u64,
        profile: String,
    },
    /// The prompts people wrote before, in any session. `Recall` answers
    /// by `tag`.
    Recall {
        tag: u64,
    },
    /// Take queued prompts back.
    Withdraw {
        session: String,
        inputs: Vec<u64>,
    },
    Stop {
        session: String,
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
    Rewind {
        tag: u64,
        session: String,
        to: Seq,
    },
    /// Go on with a turn that failed, was stopped or was cut by a restart:
    /// the model is asked again with the context as it is, and no new
    /// message. `Done` or `Failed` answers by `tag`.
    Continue {
        tag: u64,
        session: String,
    },
    /// Change the session's settings; what is absent stays. An empty name
    /// clears it, and the effort `default` leaves the choice to the
    /// provider: during a turn these wait for its end.
    ///
    /// A `profile` is one of `Profiles`, or empty for the default: the
    /// session goes on as the owner's configuration says of that profile
    /// now, with its model, prompts, tools, rules and effort. Only a
    /// session a person began can. A `shell` names one of the session's
    /// shells and the words it runs with from now on, read where the
    /// session's shells ran when it began. It is how a person moves a
    /// conversation to another directory, host or container, as far as the
    /// words it is run with say: no other conversation moves with it. A
    /// `switch` turns off for this conversation, or on again, an MCP server
    /// or a profile for agents that its grant holds: no grant changes, and
    /// no other conversation.
    /// `Done` or `Failed` answers by `tag`: no record need follow, where
    /// nothing is different or the turn has yet to end.
    Set {
        tag: u64,
        session: String,
        name: Option<String>,
        effort: Option<Effort>,
        profile: Option<String>,
        shell: Option<Launch>,
        switch: Option<Switch>,
    },
    /// Summarize the context now. `Done` or `Failed` answers by `tag`.
    Compact {
        tag: u64,
        session: String,
        focus: Option<String>,
    },
    /// Send the prefix the next turn would send to the provider, for the
    /// least answer it takes, so that it keeps the prefix: what it metered
    /// is one `attempt` in the log, and no message joins the conversation.
    /// `Done` answers once the exchange is written, and `Failed` a session
    /// at work, one whose conversation has not begun, or a request that did
    /// not reach the provider.
    Warm {
        tag: u64,
        session: String,
    },
    /// The end of a turn, the `done` record `seq`, was looked at.
    Seen {
        session: String,
        seq: Seq,
    },
    /// Put a session away, with every agent beneath it: out of the list,
    /// kept on disk beside the sessions. Only one a person began, and only
    /// while nothing runs in it. `Gone` tells every list, and `Done` or
    /// `Failed` answers by `tag`.
    Archive {
        tag: u64,
        session: String,
    },
    /// Delete a session, with every agent beneath it: out of the list, its
    /// files gone. Only one a person began, and only while nothing runs in
    /// it. `Deleted` tells every list, and `Done` or `Failed` answers by
    /// `tag`; `Done` comes once the files are gone.
    Delete {
        tag: u64,
        session: String,
    },
    /// Bring back a session that was put away, by its whole id. Its brief
    /// tells every list, and `Done` or `Failed` answers by `tag`.
    Restore {
        tag: u64,
        session: String,
    },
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
    },
    /// The person did `what` in the client, with `session` on screen: a
    /// command that asks the owner for nothing, a session shown. It
    /// changes nothing and is answered by nothing: the owner keeps it
    /// with what it was asked, as how the person works.
    Did {
        session: String,
        what: String,
    },
}

/// What comes down to a client.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Down {
    /// The answer to `Hello`. A client of another version leaves.
    Hello {
        version: u32,
    },
    /// Sessions that are new to the list, or changed.
    Briefs {
        briefs: Vec<Brief>,
    },
    /// Sessions that left the list: they were put away.
    Gone {
        sessions: Vec<String>,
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
        profiles: Vec<String>,
    },
    /// The files of the profile's mounts, by mount and then by name.
    Loadable {
        tag: u64,
        files: Vec<Loadable>,
    },
    /// The prompts the owner was sent before, the newest first, each once:
    /// as many as it gives at a time. None where it kept none.
    Recall {
        tag: u64,
        prompts: Vec<String>,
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
    /// Records of a session, from `from` on.
    Page {
        tag: u64,
        session: String,
        from: Seq,
        records: Vec<Arc<Record>>,
    },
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

/// A session at a glance: what a view shows of it besides its history, and
/// cannot work out from a window of the log.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Glance {
    pub name: Option<String>,
    pub profile: String,
    pub model: String,
    pub effort: Option<Effort>,
    /// The shells, and what the commands of each run through.
    pub shells: Vec<Shell>,
    /// What the grant holds that a conversation may be without, by the
    /// tool it is of: the servers of `mcp`, the profiles of `agent`.
    pub held: BTreeMap<String, Vec<String>>,
    /// Those of them the person turned off for this conversation.
    pub off: BTreeMap<String, BTreeSet<String>>,
    /// Prompts no turn has taken yet.
    pub queue: Vec<Accepted>,
    pub turns: u64,
    /// When it last took a prompt, or began or ended a turn.
    pub active_ms: u64,
    pub usage: UsageTotal,
    /// What the provider counted for the context, until it is made anew.
    pub measured: Option<Usage>,
    /// When it counted that, on the wall, and what the same prompt costs
    /// with none of it cached, where the rates say.
    pub measured_ms: u64,
    pub cold_usd: Option<f64>,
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
                self.measured = None;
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
                for tool in ["mcp", "agent"] {
                    let held = grant.held(tool).unwrap_or_default();
                    let held = held.into_iter().map(str::to_owned).collect();

                    self.held.insert(tool.to_owned(), held);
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
                self.queue.retain(|input| input.id != *taken);
            }

            Record::Started { turn, at_ms } => {
                self.turns = *turn;
                self.active_ms = *at_ms;
            }
            Record::Done(done) => self.active_ms = done.timing.ended_unix_ms,

            Record::Attempt(attempt) => {
                self.usage.count(attempt);

                let measures = attempt.error.is_none()
                    && attempt.purpose != Purpose::Summary
                    && attempt.usage.is_some();
                if measures {
                    self.measured = attempt.usage;
                    self.measured_ms = attempt.ended_unix_ms;
                    self.cold_usd = attempt.cold_usd_estimate;
                }
            }

            Record::Edit(edit) => {
                if let Some(frame) = &edit.frame {
                    self.model = frame.model.clone();
                    self.cache_ttl = frame.cache_ttl;
                }
                self.measured = None;
            }
            Record::Rewind { .. } => self.measured = None,

            _ => {}
        }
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
}

impl Stream {
    pub fn is_empty(&self) -> bool {
        self.reasoning.is_empty() && self.text.is_empty() && !self.calling
    }

    pub fn live(&mut self, live: &Live) {
        match live {
            Live::Delta(Delta::Reasoning(more)) => self.reasoning.push_str(more),
            Live::Delta(Delta::Text(more)) => self.text.push_str(more),
            Live::Delta(Delta::Call) => self.calling = true,
            Live::Dropped => *self = Self::default(),
            Live::Asked { .. } => {}
        }
    }

    /// The reply became a record, or the turn ended without one.
    pub fn record(&mut self, record: &Record) {
        let over = match record {
            Record::Message { message, .. } => message.role == Role::Assistant,
            Record::Done(_) => true,
            _ => false,
        };

        if over {
            *self = Self::default();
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
        if self.calling {
            events.push(Live::Delta(Delta::Call));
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

/// What a view needs from its owner next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    /// Up to `limit` records ending at `before`, to hand to `Mirror::page`.
    Read { before: Seq, limit: usize },
    /// A record was missed or subscription has not begun: subscribe again.
    Subscribe { after: Option<Seq> },
}

/// A session as one view holds it: a window of the log that ends at its
/// head, and what the window means.
pub struct Mirror {
    /// Records `history.first()..history.next()`.
    records: VecDeque<Arc<Record>>,
    history: History,
    pub glance: Glance,
    pub status: Option<Status>,
    pub runtime: Runtime,
    pub stream: Stream,
    pub question: Option<Question>,
    pub fault: Option<WireError>,
    /// Whether this mirror has received at least one `Head`.
    has_head: bool,
    /// An event came that does not follow the last: nothing is taken until
    /// the next `Head`.
    lost: bool,
    /// The first record of the window a lost connection interrupted: after
    /// the next `Head`, the window is read back at least this far again.
    resume: Option<Seq>,
    /// Records it reads back at a time.
    page: usize,
}

impl Mirror {
    pub fn new(page: usize) -> Self {
        Self {
            records: VecDeque::new(),
            history: History::new(0),
            glance: Glance::default(),
            status: None,
            runtime: Runtime::default(),
            stream: Stream::default(),
            question: None,
            fault: None,
            has_head: false,
            lost: true,
            resume: None,
            page,
        }
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    /// Whether an `Event::Head` at `next` with `catchup_len` records joins
    /// cleanly onto the history already held by this mirror.
    pub fn joins(&self, next: Seq, catchup_len: usize) -> bool {
        self.has_head && self.history.next().checked_add(catchup_len as Seq) == Some(next)
    }

    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Head {
                next,
                glance,
                status,
                runtime,
                catchup,
            } => {
                // What was held is kept when nothing was missed, or when
                // `catchup` bridges `self.history.next()..next` cleanly.
                // `glance` is already at `next`, so `catchup` is never
                // re-applied to `self.glance`.
                let joins = self.joins(next, catchup.len());
                if joins {
                    for record in catchup {
                        self.history.push(&record);
                        self.records.push_back(record);
                    }
                } else {
                    self.records.clear();
                    self.history = History::new(next);
                }
                self.has_head = true;
                self.lost = false;

                self.glance = *glance;
                self.runtime = runtime;
                self.stream = Stream::default();
                self.question = None;
                self.fault = None;
                self.set(status);
            }

            _ if self.lost => {}

            Event::Record { seq, record } => {
                if seq != self.history.next() {
                    self.lost = true;
                    return;
                }

                self.glance.apply(&record);
                self.stream.record(&record);
                self.history.push(&record);
                self.records.push_back(record);
            }

            Event::Live(Live::Asked { call, why, loads }) => {
                self.question = Some(Question { call, why, loads });
            }
            Event::Live(live) => self.stream.live(&live),

            Event::Status { status, runtime } => {
                self.runtime = runtime;
                self.set(status);
            }
            Event::Fault(error) => self.fault = Some(error),
        }
    }

    /// The connection to the owner went. The records are kept; what only a
    /// live connection tells is not, and nothing more is taken until the
    /// next `Head`.
    pub fn lose(&mut self) {
        self.lost = true;
        self.resume = Some(self.history.first());
        self.status = None;
        self.runtime = Runtime::default();
        self.stream = Stream::default();
        self.question = None;
    }

    fn set(&mut self, status: Option<Status>) {
        let asking = matches!(&status, Some(status) if status.phase == Phase::Approval);
        if !asking {
            self.question = None;
        }
        self.status = status;
    }

    /// What to ask the owner for. `more` says the user wants to see further
    /// back than the tree goes; without it, a window is read back only until
    /// it shows a turn.
    pub fn want(&self, more: bool) -> Option<Want> {
        if self.lost {
            return Some(Want::Subscribe {
                after: self.has_head.then_some(self.history.next()),
            });
        }

        let first = self.history.first();
        let shows = self.history.whole() && !self.history.nodes().is_empty();
        // A reconnect reads back what the loss took from the screen, not
        // only until some turn shows: that would drop the history the
        // person already had.
        let enough = shows && self.resume.is_none_or(|resume| first <= resume);
        if first == 0 || (enough && !more) {
            return None;
        }

        let limit = (first as usize).min(self.page);
        Some(Want::Read {
            before: first,
            limit,
        })
    }

    /// Takes records read back from `from`. They are kept if they end where
    /// the window begins: anything else answers a question no longer asked.
    pub fn page(&mut self, from: Seq, records: Vec<Arc<Record>>) {
        let joins = from + records.len() as Seq == self.history.first();
        if self.lost || !joins || records.is_empty() {
            return;
        }

        for record in records.into_iter().rev() {
            self.records.push_front(record);
        }
        self.history = History::of(from, self.records.make_contiguous());
    }

    /// Keeps only the records from `seq` on: a window that would hold more
    /// than its owner may give up its beginning. `seq` is clamped to the
    /// window: at or before its first record nothing goes, and at or past
    /// its next the window is left empty there. Where the log is stays: the
    /// next record, the glance, the status, the reply arriving and the
    /// question are not read again from what went. The tree is folded from
    /// what is kept, so a turn whose `started` went shows when a window
    /// holds it whole, as any window shows only whole turns. A loss that
    /// asked to read back to where its window began asks no further back
    /// than what is kept.
    pub fn trim_before(&mut self, seq: Seq) {
        let first = self.history.first();
        let keep = seq.clamp(first, self.history.next());
        if keep == first {
            return;
        }

        let gone = (keep - first) as usize;
        self.records.drain(..gone);
        self.history = History::of(keep, self.records.make_contiguous());

        self.resume = self.resume.map(|resume| resume.max(keep));
    }
}
