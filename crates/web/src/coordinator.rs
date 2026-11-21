//! One page's view of the owner's sessions, as values.
//!
//! This is the browser's half of the contract in
//! `docs/research/web-client-plan.md` and nothing more: it holds the state a
//! page cannot work out for itself (the roster, the window of one session,
//! what a prompt in flight may have done) and answers every action with the
//! lines to send and the state to render. It reads no clock, touches no
//! socket and parses no protocol in the page: time arrives with what the page
//! says is in sight, and the owner's lines arrive as they came.
//!
//! A prompt is the one thing here that can be lost between two people. It is
//! kept with its key and its text until the session's own record, its
//! refusal, or the queue a head shows settles it, and a connection that goes
//! leaves it unresolved rather than gone: sending it again under the same key
//! is something the session takes once. A session that leaves the list leaves
//! nothing to settle it, so its text is kept where the person can take it,
//! with the fact that it may have arrived, and the page's one slot is free.
use crate::{
    abi::ANSWER_MOST,
    action::{Action, valid_client},
    blocks::{name, project},
    state::{Answer, BlockOut, PendingOut, QuestionOut, Recovered, Refused, Row, State},
};
use lh_core::{
    conversation::PROMPT_LIMIT,
    policy::Approval,
    status::Phase,
    value::{Kind as ValueKind, Load},
};
use lh_session::{
    protocol::{Down, Event, Glance, Mirror, Up, VERSION, Want},
    record::{Accepted, Record, Seq},
    roster::{self, Attention, Brief},
};
use lh_view::{
    dwell::Dwell,
    page::{self, Key},
    roster::{label, news},
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

/// Records one read asks for: the most the owner gives in one page.
pub const PAGE: usize = lh_session::protocol::PAGE_RECORDS;
/// Pages of one backfill or one reconciliation, before a page must ask.
pub const PAGES_MOST: u32 = 32;
/// Records the window of the session shown keeps, live and read back alike.
pub const RECORDS_MOST: usize = 512;
/// Encoded wire bytes retained in the history window.
const HISTORY_MOST: usize = 128 * 1024 * 1024;
/// Lines of the owner's one answer carries: one write at a time is the
/// page's, and this bounds what one exchange can put in its hand.
pub const UP_MOST: usize = 32;

/// Whether a connection to the owner is up, and whether it is one this page
/// can speak over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connection {
    /// Nothing is connected. A page should connect.
    Offline,
    /// A stream is open and the owner has not greeted this page yet.
    Connecting,
    /// The owner greeted this page and sent the list its watch asked for.
    Online,
    /// The owner speaks another version: nothing more is sent.
    Incompatible,
}

impl Connection {
    /// How the state words it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Connecting => "connecting",
            Self::Online => "online",
            Self::Incompatible => "incompatible",
        }
    }
}

/// What the owner said of itself, if anything yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hello {
    Unknown,
    Spoken,
    Else(u32),
}

/// A prompt this page sent that nothing has settled.
struct Pending {
    session: String,
    key: u64,
    text: String,
    /// Where the window ended when it was sent: what a reconciliation reads
    /// back from.
    at: Seq,
    /// Nothing has established whether the session took it.
    uncertain: bool,
    /// The connection its line last went out on: one replay per connection.
    sent_in: u64,
}

impl Pending {
    fn prompt(&self) -> Up {
        Up::Prompt {
            session: self.session.clone(),
            key: self.key,
            text: self.text.clone(),
            load: Vec::new(),
        }
    }
}

/// The read this page asked for and has not been answered.
struct Reading {
    tag: u64,
    session: String,
    from: Seq,
    limit: usize,
}

/// Encoded live records and pages, charged through the last record of each
/// batch. A partially retained page still carries its whole charge.
#[derive(Default)]
struct WindowBytes {
    batches: BTreeMap<Seq, usize>,
    total: usize,
}

impl WindowBytes {
    fn add(&mut self, through: Seq, bytes: usize) {
        let previous = self.batches.insert(through, bytes).unwrap_or(0);
        self.total = self.total - previous + bytes;
    }

    fn drop_before(&mut self, first: Seq) {
        while self
            .batches
            .first_key_value()
            .is_some_and(|(seq, _)| *seq < first)
        {
            if let Some((_, bytes)) = self.batches.pop_first() {
                self.total -= bytes;
            }
        }
    }

    fn fit(&mut self, mut first: Seq, limit: usize) -> Seq {
        self.drop_before(first);
        while self.total > limit {
            let Some((through, bytes)) = self.batches.pop_first() else {
                break;
            };
            self.total -= bytes;
            first = through + 1;
        }
        first
    }
}

/// The question a person is asked, with the name the answer must carry.
struct Asking {
    wire: String,
    out: QuestionOut,
}

/// One page's coordinator.
pub struct Coordinator {
    /// Who this page's prompts are from, as it said in its `connect`.
    client: Option<String>,
    connection: Connection,
    /// A stream this page opened is up.
    connected: bool,
    hello: Hello,
    /// One count of connections, so that a control seen on one of them is
    /// no control on the next.
    generation: u64,
    /// The list arrived since the watch was sent.
    watched: bool,
    /// The next `briefs` is the whole list, not news of it.
    snapshot: bool,
    briefs: BTreeMap<String, Brief>,
    selected: Option<String>,
    profiles: Vec<String>,
    profiles_tag: Option<u64>,
    creating: Option<u64>,
    notice: Option<String>,
    pending: Option<Pending>,
    /// A prompt whose session left the list before anything settled it: its
    /// text is the person's, and whether it arrived is not this page's to say.
    recovered: Option<Recovered>,
    /// The call whose question the person answered: not theirs to answer
    /// again while the owner still asks it.
    answered: Option<String>,
    /// A stop went out and nothing says the turn heard it.
    stopping: bool,
    mirror: Mirror,
    window_bytes: WindowBytes,
    subscribing: bool,
    /// The subscription of the session shown has begun.
    head: bool,
    /// Where the head of that subscription said the window begins: a control
    /// drawn under another head is no control under this one.
    head_next: Seq,
    reading: Option<Reading>,
    /// Pages read for one operation.
    pages: u32,
    /// The person asked for records before the window.
    further: bool,
    /// A bound was reached: nothing is read back unasked for this window.
    capped: bool,
    /// Records went to keep the window in its bound.
    trimmed: bool,
    /// The most recent exchange could not show the history it held.
    projection_cut: bool,
    /// The next earlier page at this boundary could not fit in the mirror.
    oversize_at: Option<Seq>,
    /// The latest `done` whose footer made it into the last exchange.
    visible_end: Option<Seq>,
    dwell: Dwell,
    /// The end of a turn this page said was looked at.
    seen: Option<Seq>,
    /// This page's own number for what it sends: only grows, so the session
    /// takes one twice as one.
    key: u64,
    /// This page's number for what it asks that is answered by one.
    tag: u64,
    up: VecDeque<Up>,
    submitted: bool,
    refused: Option<Refused>,
}

impl Default for Coordinator {
    fn default() -> Self {
        Self {
            client: None,
            connection: Connection::Offline,
            connected: false,
            hello: Hello::Unknown,
            generation: 0,
            watched: false,
            snapshot: false,
            briefs: BTreeMap::new(),
            selected: None,
            profiles: Vec::new(),
            profiles_tag: None,
            creating: None,
            notice: None,
            pending: None,
            recovered: None,
            answered: None,
            stopping: false,
            mirror: Mirror::new(PAGE),
            window_bytes: WindowBytes::default(),
            subscribing: false,
            head: false,
            head_next: 0,
            reading: None,
            pages: 0,
            further: false,
            capped: false,
            trimmed: false,
            projection_cut: false,
            oversize_at: None,
            visible_end: None,
            dwell: Dwell::default(),
            seen: None,
            key: 0,
            tag: 0,
            up: VecDeque::new(),
            submitted: false,
            refused: None,
        }
    }
}

impl Coordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Takes one framed input and answers what follows it: the lines to
    /// send and the state to render, as UTF-8 JSON. `None` where the bytes
    /// are not a known frame or page action. An unrecognized owner line
    /// does not apply anything, but still returns the current state.
    pub fn take(&mut self, input: &[u8]) -> Option<Vec<u8>> {
        let (frame, rest) = input.split_first()?;

        match *frame {
            b'!' => {
                let action: Action = serde_json::from_slice(rest).ok()?;
                Some(self.act(action))
            }
            b'+' => Some(match serde_json::from_slice(trimmed(rest)) {
                Ok(down) => self.receive(down, rest.len()),
                Err(_) => {
                    if self.connected && !matches!(self.hello, Hello::Else(_)) {
                        self.notice = Some("the page could not read a line from the owner".into());
                    }
                    self.encode(Vec::new())
                }
            }),
            _ => None,
        }
    }

    /// Takes one action of the page's.
    fn act(&mut self, action: Action) -> Vec<u8> {
        self.submitted = false;
        if action.is_intent() {
            self.notice = None;
        }
        let moment = action.moment();

        match action {
            Action::Connect { client } => self.connect(&client),
            Action::Lost => self.lost(),
            Action::Select { session } => self.select(session),
            Action::Profiles => self.profiles(),
            Action::Create { profile, directory } => self.create(profile, directory),
            Action::Send { session, text } => self.send_prompt(&session, text),
            Action::Stop { session, token } => self.stop(&session, &token),
            Action::Answer {
                session,
                token,
                allow,
            } => self.answer(&session, &token, allow),
            Action::Earlier { session } => self.earlier(&session),
            Action::RetryPrompt => self.retry(),
            Action::DismissRecovered => self.dismiss_recovered(),
            Action::Sight { session, seq, .. } => match moment {
                Some(now_ms) => self.sight(session, seq, now_ms),
                None => self.notice = Some("the page sent a time that is not one".into()),
            },
        }
        self.flow();
        self.encode(Vec::new())
    }

    /// The stream a page opened is up: greet the owner as this page, and
    /// ask for the list.
    fn connect(&mut self, client: &str) {
        if !valid_client(client) {
            self.notice = Some("a page's name is sixteen hex digits, not all zero".into());
            return;
        }
        let fresh = self.client.as_deref() != Some(client);
        self.client = Some(client.to_owned());
        self.connected = true;
        self.generation = self.generation.saturating_add(1);
        self.hello = Hello::Unknown;
        self.watched = false;
        self.snapshot = true;
        self.subscribing = false;
        self.head = false;
        self.head_next = 0;
        self.reading = None;
        self.pages = 0;
        self.further = false;
        self.capped = false;
        self.trimmed = false;
        self.oversize_at = None;
        self.visible_end = None;
        self.answered = None;
        self.stopping = false;
        self.dwell.forget();
        self.mirror.lose();

        if fresh {
            // Another document: it replays nothing, and what it sent under
            // its own name is not this page's.
            self.pending = None;
            self.recovered = None;
            self.key = 0;
            self.briefs.clear();
            self.selected = None;
            self.creating = None;
        }

        self.settle();
        self.send(Up::Hello {
            version: VERSION,
            client: client.to_owned(),
            attended: true,
            build: String::new(),
        });
    }

    /// The stream went. What only a connection tells goes with it; what a
    /// prompt may have done stays, unresolved.
    fn lost(&mut self) {
        self.connected = false;
        self.hello = Hello::Unknown;
        self.watched = false;
        self.snapshot = true;
        self.subscribing = false;
        self.head = false;
        self.head_next = 0;
        self.reading = None;
        self.pages = 0;
        self.further = false;
        self.mirror.lose();
        self.dwell.forget();
        if self.answered.take().is_some() {
            self.notice =
                Some("the connection went while the answer was sent: it may have arrived".into());
        }
        self.settle();

        if self.stopping {
            self.stopping = false;
            self.notice =
                Some("the connection went while the stop was sent: it may be taken".into());
        }
        if self.creating.take().is_some() {
            self.notice = Some(
                "the connection went while a session was being made: the draft may not have opened"
                    .into(),
            );
        }
        if let Some(pending) = self.pending.as_mut() {
            pending.uncertain = true;
        }
    }

    /// Follows `session`, or nothing.
    fn select(&mut self, session: Option<String>) {
        if let Some(id) = &session
            && !self.briefs.contains_key(id)
        {
            self.notice = Some(format!("no session {}: the list is what there is", id));
            return;
        }
        self.show(session);
    }

    fn show(&mut self, session: Option<String>) {
        if self.selected == session {
            return;
        }
        if let Some(old) = self.selected.take() {
            self.send(Up::Leave { session: old });
        }
        self.reset_window();
        self.selected = session;
    }

    /// Forgets the window of the session shown: another session is followed
    /// from its own head, and what was read of the last is left.
    fn reset_window(&mut self) {
        self.mirror = Mirror::new(PAGE);
        self.window_bytes = WindowBytes::default();
        self.subscribing = false;
        self.head = false;
        self.head_next = 0;
        self.reading = None;
        self.pages = 0;
        self.further = false;
        self.capped = false;
        self.trimmed = false;
        self.oversize_at = None;
        self.visible_end = None;
        self.answered = None;
        self.dwell.forget();
        self.seen = None;
    }

    /// Which profiles a new session can be of.
    fn profiles(&mut self) {
        if self.connection != Connection::Online {
            self.notice = Some("not read: there is no connection".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.profiles_tag = Some(self.tag);
        self.send(Up::Profiles { tag: self.tag });
    }

    /// A session of `profile`, in `directory` on the owner's machine: empty
    /// is the owner's home, and a path is a directory that is there.
    fn create(&mut self, profile: String, directory: String) {
        if self.connection != Connection::Online {
            self.notice = Some("not made: there is no connection".into());
            return;
        }
        if self.creating.is_some() {
            self.notice = Some("a session is already being made".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.creating = Some(self.tag);
        self.send(Up::Create {
            tag: self.tag,
            profile,
            directory,
            shells: Vec::new(),
            auto: false,
        });
    }

    /// Sends a draft to the session on screen.
    fn send_prompt(&mut self, session: &str, text: String) {
        if self.connection != Connection::Online || !self.ready() {
            self.notice = Some("not sent: the session is not connected".into());
            return;
        }
        if self.selected.as_deref() != Some(session) {
            self.notice = Some("not sent: that is not the session on screen".into());
            return;
        }
        if text.trim().is_empty() {
            self.notice = Some("not sent: nothing was written".into());
            return;
        }
        if text.len() > PROMPT_LIMIT {
            self.notice = Some("not sent: it is longer than a prompt may be".into());
            return;
        }
        if self.pending.is_some() {
            self.notice = Some("not sent: a prompt of this page is unresolved".into());
            return;
        }

        self.key = self.key.saturating_add(1);
        self.pending = Some(Pending {
            session: session.to_owned(),
            key: self.key,
            text: text.clone(),
            at: self.mirror.history().next(),
            uncertain: false,
            sent_in: self.generation,
        });
        self.send(Up::Prompt {
            session: session.to_owned(),
            key: self.key,
            text,
            load: Vec::new(),
        });
        self.submitted = true;
    }

    /// Sends the unresolved prompt again, under the key it already has.
    fn retry(&mut self) {
        if !self.ready() {
            self.notice = Some("not sent: the session is not connected".into());
            return;
        }
        let Some(pending) = self.pending.as_ref() else {
            self.notice = Some("nothing is unresolved".into());
            return;
        };
        if self.selected.as_deref() != Some(pending.session.as_str()) {
            self.notice = Some("not sent: that prompt is of a session not on screen".into());
            return;
        }
        let prompt = pending.prompt();

        if let Some(pending) = self.pending.as_mut() {
            pending.uncertain = false;
            pending.sent_in = self.generation;
        }
        self.send(prompt);
    }

    /// Sends the prompt again on a connection that has just begun, and only
    /// where it is still the session on screen: the session takes a key once.
    fn replay(&mut self) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if pending.sent_in == self.generation
            || self.selected.as_deref() != Some(pending.session.as_str())
            || self.mirror.history().first() > pending.at
        {
            return;
        }
        let prompt = pending.prompt();

        if let Some(pending) = self.pending.as_mut() {
            pending.sent_in = self.generation;
            pending.uncertain = false;
        }
        self.send(prompt);
    }

    /// Stops the turn of the session on screen, if the control is the one
    /// showing now.
    fn stop(&mut self, session: &str, token: &str) {
        if self.selected.as_deref() != Some(session) || self.connection != Connection::Online {
            self.notice = Some("that stop is out of date".into());
            return;
        }
        if self.stop_token().as_deref() != Some(token) {
            self.notice = Some("that stop is out of date".into());
            return;
        }
        self.send(Up::Stop {
            session: session.to_owned(),
        });
        self.stopping = true;
    }

    /// Answers the call the owner asks about, if the control is the one
    /// showing now. Nothing else gives consent.
    fn answer(&mut self, session: &str, token: &str, allow: bool) {
        let Some(asking) = self.asking() else {
            self.notice = Some("there is no question to answer".into());
            return;
        };
        if self.selected.as_deref() != Some(session) || asking.out.token != token {
            self.notice = Some("that approval is out of date: read it again".into());
            return;
        }
        let approval = if allow {
            Approval::AllowOnce
        } else {
            Approval::Deny
        };

        self.send(Up::Answer {
            session: session.to_owned(),
            call: asking.wire.clone(),
            approval,
            note: None,
        });
        self.answered = Some(asking.wire);
        self.stopping = false;
    }

    /// Reads records before the window shown.
    fn earlier(&mut self, session: &str) {
        if self.selected.as_deref() != Some(session) {
            self.notice = Some("that page is not on screen".into());
            return;
        }
        if self.connection != Connection::Online || !self.head {
            self.notice = Some("not read: there is no connection".into());
            return;
        }
        if !self.older() {
            self.notice = Some("the session begins here".into());
            return;
        }
        if self.reading.is_some() {
            return;
        }
        if self.projection_cut || !self.earlier_fits() {
            self.notice = Some("earlier history is outside this window's limit".into());
            return;
        }
        // One page of reading is one operation: the pages of the last are
        // not this one's bound.
        self.pages = 0;
        self.further = true;
    }

    /// What the page says is in sight, on its own clock.
    fn sight(&mut self, session: Option<String>, seq: Option<String>, now_ms: u64) {
        let eligible = match (session, seq) {
            (Some(session), Some(seq)) if self.selected.as_deref() == Some(session.as_str()) => {
                seq.parse::<Seq>().ok()
            }
            _ => None,
        };
        let eligible = eligible.filter(|seq| {
            self.visible_end == Some(*seq) && self.seen != Some(*seq) && self.ready()
        });

        let Some(seq) = self.dwell.sample(eligible, now_ms) else {
            return;
        };
        let Some(session) = self.selected.clone() else {
            return;
        };

        self.seen = Some(seq);
        self.send(Up::Seen { session, seq });
    }

    /// Takes one line of the owner's.
    fn receive(&mut self, down: Down, wire_bytes: usize) -> Vec<u8> {
        self.submitted = false;

        // Nothing of the owner's is applied outside a connection this page
        // opened: the tail of a stream that went is not news.
        if !self.connected {
            return self.encode(Vec::new());
        }

        if self.hello != Hello::Spoken && !matches!(down, Down::Hello { .. }) {
            return self.encode(Vec::new());
        }
        let mut recorded = Vec::new();
        match down {
            Down::Hello { version } => self.on_hello(version),
            Down::Briefs { briefs } => self.on_briefs(briefs),
            Down::Gone { sessions } => self.on_gone(sessions, "was put away"),
            Down::Deleted { sessions } => self.on_gone(sessions, "was deleted"),
            Down::Created { tag, session } => self.on_created(tag, session),
            Down::Profiles { tag, profiles } => {
                if self.profiles_tag == Some(tag) {
                    self.profiles_tag = None;
                    self.profiles = profiles;
                }
            }
            Down::Done { tag } => self.on_replied(tag, None),
            Down::Failed { tag, error } => self.on_replied(tag, Some(error)),
            Down::Event { session, event } => {
                recorded = self.on_event(session, event, wire_bytes);
            }
            Down::Page {
                tag,
                session,
                from,
                records,
            } => self.on_page(tag, session, from, records, wire_bytes),
            // Recall and Loadable are a later milestone's: nothing asks for
            // them yet, and nothing of them is kept.
            _ => {}
        }
        self.flow();
        self.encode(recorded)
    }

    fn on_hello(&mut self, version: u32) {
        if self.hello != Hello::Unknown {
            return;
        }
        self.hello = if version == VERSION {
            self.send(Up::Watch);
            Hello::Spoken
        } else {
            Hello::Else(version)
        };

        if let Hello::Else(version) = self.hello {
            self.notice = Some(format!(
                "this page speaks version {VERSION} and the owner speaks {version}"
            ));
        }
        self.settle();
    }

    /// Takes the list: the first after a watch is all of it, and the rest is
    /// what changed.
    fn on_briefs(&mut self, briefs: Vec<Brief>) {
        if self.snapshot {
            // The list of a connection that begins replaces the one before
            // it: what it does not hold is no session of the owner's now.
            self.snapshot = false;
            let listed: BTreeMap<String, Brief> = briefs
                .into_iter()
                .map(|brief| (brief.id.clone(), brief))
                .collect();
            let left: Vec<String> = self
                .briefs
                .keys()
                .filter(|id| !listed.contains_key(*id))
                .cloned()
                .collect();
            self.briefs = listed;
            self.watched = true;
            self.settle();
            for id in &left {
                self.departed(id, "left the list");
            }

            return;
        }

        for brief in briefs {
            self.briefs.insert(brief.id.clone(), brief);
        }
        self.watched = true;
        self.settle();
    }

    fn on_gone(&mut self, sessions: Vec<String>, how: &str) {
        for id in &sessions {
            self.departed(id, how);
        }
    }

    /// A session left the list: there is none to follow, and nothing this
    /// page holds can settle a prompt to it. The text of such a prompt is
    /// kept, with the fact that it may have arrived.
    fn departed(&mut self, id: &str, how: &str) {
        self.briefs.remove(id);

        if self.selected.as_deref() == Some(id) {
            self.show(None);
            self.notice = Some(format!("the session on screen {how}"));
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.session == id)
        {
            self.strand(how);
        }
    }

    /// The session of the prompt in the air is no longer one the owner
    /// lists: no record of it, its queue or its refusal can come, so the
    /// prompt stops holding the page's one slot. Its text is kept whole,
    /// uncertain, where the person can take it.
    fn strand(&mut self, how: &str) {
        if self.recovered.is_some() {
            // One kept prompt is what the state carries: until the person
            // clears it, the second one stays in the air, uncertain.
            if let Some(pending) = self.pending.as_mut() {
                pending.uncertain = true;
                self.notice = Some(format!(
                    "the prompt to {} cannot be confirmed: clear the held prompt to send another",
                    pending.session
                ));
            }
            return;
        }

        let Some(Pending { session, text, .. }) = self.pending.take() else {
            return;
        };
        self.notice = Some(format!(
            "the prompt to {session} may have arrived: the session {how}"
        ));
        self.recovered = Some(Recovered { session, text });
    }

    /// Puts the kept prompt away: the person has its text, and the slot it
    /// held is free.
    fn dismiss_recovered(&mut self) {
        self.recovered = None;

        // A prompt that waited for that slot takes it now: its own session
        // left the list too, and no page holds words nothing can settle.
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !self.briefs.contains_key(&pending.session))
        {
            self.strand("left the list");
        }
    }

    fn on_created(&mut self, tag: u64, session: String) {
        if self.creating != Some(tag) {
            return;
        }
        self.creating = None;

        // Created is the authority for a new draft. It need not be in any
        // roster until the first record, but the creator can work in it now.
        self.show(Some(session));
    }

    fn on_replied(&mut self, tag: u64, error: Option<String>) {
        if self
            .reading
            .as_ref()
            .is_some_and(|reading| reading.tag == tag)
        {
            self.reading = None;
            self.capped = true;
        }
        let making = self.creating == Some(tag);
        if making {
            self.creating = None;
        }
        if self.profiles_tag == Some(tag) {
            self.profiles_tag = None;
        }
        let Some(error) = error else {
            return;
        };
        let why = one_line(&error);

        self.notice = Some(match making {
            true => format!("the session was not made: {why}"),
            false => format!("not done: {why}"),
        });
    }

    /// Takes what happened in a session. A prompt of this page's is settled
    /// by the session that holds it, shown or not; nothing else of a session
    /// that is no longer shown changes what is on screen.
    fn on_event(
        &mut self,
        session: String,
        event: Event,
        wire_bytes: usize,
    ) -> Vec<(String, String)> {
        if let Event::Refused { client, key, error } = &event
            && self.client.as_deref() == Some(client.as_str())
        {
            self.refused_prompt(&session, *key, error);
        }
        if self.selected.as_deref() != Some(session.as_str()) {
            return Vec::new();
        }

        if !self.head && !matches!(&event, Event::Head { .. }) {
            return Vec::new();
        }
        match &event {
            Event::Head { next, glance, .. } => self.begin_head(*next, glance),
            Event::Record { seq, record } => {
                if *seq != self.mirror.history().next() {
                    self.mirror.lose();
                    self.head = false;
                    self.reading = None;
                    self.dwell.forget();
                    self.answered = None;
                    return Vec::new();
                }
                self.window_bytes.add(*seq, wire_bytes);
                if let Record::Input(input) = &**record {
                    self.took(input, &session);
                }
            }
            _ => {}
        }

        let recorded = page::recorded(&self.mirror, &event);
        self.mirror.apply(event);
        self.trim();

        if self.mirror.question.is_none() {
            self.answered = None;
        }

        recorded
            .into_iter()
            .map(|(from, to)| (name(&from), name(&to)))
            .collect()
    }

    /// The subscription of the session shown begins: nothing was missed from
    /// here on, and a prompt still in the air is where the queue says.
    fn begin_head(&mut self, next: Seq, glance: &Glance) {
        if self.mirror.history().next() != next {
            self.window_bytes = WindowBytes::default();
            self.visible_end = None;
        }
        self.subscribing = false;
        self.head = true;
        self.head_next = next;
        self.pages = 0;
        self.further = false;
        self.reading = None;
        self.capped = false;
        self.oversize_at = None;

        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if Some(pending.session.as_str()) != self.selected.as_deref() {
            return;
        }
        let key = pending.key;
        let at = pending.at;
        let queued = glance
            .queue
            .iter()
            .any(|input| input.key == key && Some(input.client.as_str()) == self.client.as_deref());

        if queued {
            self.pending = None;
            return;
        }
        if let Some(pending) = self.pending.as_mut() {
            // Records were written past where it was sent from: whether the
            // session took it is not in what this window shows. Before that,
            // its own line is still to come.
            pending.uncertain = next > at;
        }
    }

    /// The session took a prompt this page sent.
    fn took(&mut self, input: &Accepted, session: &str) {
        let ours = self.client.as_deref() == Some(input.client.as_str());
        let taking = self
            .pending
            .as_ref()
            .is_some_and(|pending| ours && pending.session == session && pending.key == input.key);

        if taking {
            self.pending = None;
        }
    }

    /// The session did not take a prompt this page sent: the person has it
    /// again, and it is theirs to send as a new one.
    fn refused_prompt(&mut self, session: &str, key: u64, error: &str) {
        let why = one_line(error);
        let Some(pending) = self
            .pending
            .take_if(|pending| pending.session == session && pending.key == key)
        else {
            self.notice = Some(format!("not done: {why}"));
            return;
        };

        self.notice = Some(format!("not sent: {why}"));
        self.refused = Some(Refused {
            session: pending.session,
            text: pending.text,
        });
    }

    /// Takes the records asked for with `tag`, where they are still the ones
    /// the page is waiting for: a page for a session that is no longer shown
    /// changes nothing.
    fn on_page(
        &mut self,
        tag: u64,
        session: String,
        from: Seq,
        records: Vec<Arc<Record>>,
        wire_bytes: usize,
    ) {
        let Some(reading) = self.reading.take_if(|reading| reading.tag == tag) else {
            return;
        };
        if reading.session != session || self.selected.as_deref() != Some(session.as_str()) {
            return;
        }
        let first = self.mirror.history().first();
        if reading.from != from
            || records.len() != reading.limit
            || from.checked_add(records.len() as Seq) != Some(first)
        {
            self.capped = true;
            self.notice = Some("an earlier page did not join the history".into());
            return;
        }
        for record in &records {
            if let Record::Input(input) = &**record {
                self.took(input, &session);
            }
        }
        if self.window_bytes.total.saturating_add(wire_bytes) > HISTORY_MOST {
            // The page can still settle a receipt, but cannot grow the window.
            self.capped = true;
            self.oversize_at = Some(first);
            self.notice = Some("earlier history is larger than this window".into());
            return;
        }
        self.window_bytes.add(first - 1, wire_bytes);
        self.mirror.page(from, records);
        self.trim();
    }

    /// Asks the owner for what the window lacks: its head, or records before
    /// it, one request at a time.
    fn flow(&mut self) {
        if self.connection != Connection::Online {
            return;
        }
        let Some(session) = self.selected.clone() else {
            return;
        };
        if !self.head {
            if !self.subscribing {
                self.subscribing = true;
                self.send(Up::Subscribe { session });
            }
            return;
        }
        self.replay();
        if self.reading.is_some() {
            return;
        }

        let reconcile = self.pending.as_ref().is_some_and(|pending| {
            pending.session == session && self.mirror.history().first() > pending.at
        });
        let more = std::mem::take(&mut self.further);
        if self.capped && !more {
            return;
        }

        match self.mirror.want(more || reconcile) {
            Some(Want::Subscribe) => {
                if !self.subscribing {
                    self.subscribing = true;
                    self.send(Up::Subscribe { session });
                }
            }
            Some(Want::Read { from, limit }) => self.read(session, from, limit, more),
            None => {}
        }
    }

    fn read(&mut self, session: String, from: Seq, limit: usize, more: bool) {
        let held = self.held();

        if self.pages >= PAGES_MOST || held.saturating_add(limit) > RECORDS_MOST {
            self.capped = true;
            if more {
                self.notice = Some("earlier records are more than this window holds".into());
            }
            return;
        }

        self.pages = self.pages.saturating_add(1);
        self.tag = self.tag.saturating_add(1);
        let tag = self.tag;
        self.reading = Some(Reading {
            tag,
            session: session.clone(),
            from,
            limit,
        });
        self.send(Up::Read {
            tag,
            session,
            from,
            limit,
        });
    }

    /// Keeps the window in its bound. A prefix goes, and nothing is read back
    /// unasked for in this window: a record read again would go again.
    fn trim(&mut self) {
        let history = self.mirror.history();
        let (first, next) = (history.first(), history.next());

        let keep = first.max(next.saturating_sub(RECORDS_MOST as u64));
        let keep = self.window_bytes.fit(keep, HISTORY_MOST);
        if keep > first {
            self.mirror.trim_before(keep);
            self.trimmed = true;
            self.capped = true;
        }
    }

    /// The records the window holds.
    fn held(&self) -> usize {
        let history = self.mirror.history();

        (history.next() - history.first()) as usize
    }

    /// The session shown has said where its records begin: it could take a
    /// draft now. Not a transport flag.
    fn ready(&self) -> bool {
        self.connection == Connection::Online && self.head && self.selected.is_some()
    }

    /// There are records before the window shown.
    fn older(&self) -> bool {
        self.head && self.connection == Connection::Online && self.mirror.history().first() > 0
    }

    fn earlier_fits(&self) -> bool {
        let first = self.mirror.history().first();
        let limit = first.min(PAGE as Seq) as usize;

        self.oversize_at != Some(first) && self.held().saturating_add(limit) <= RECORDS_MOST
    }

    fn phase(&self) -> Option<Phase> {
        self.mirror.status.as_ref().map(|status| status.phase)
    }

    fn shown_end(&self, blocks: &[BlockOut]) -> Option<(Seq, String)> {
        let (seq, turn) = self.mirror.history().last_done()?;
        let id = name(&Key::Footer(turn));

        (self.ready() && blocks.iter().any(|block| block.id == id)).then_some((seq, id))
    }

    fn watch_end(&mut self, end: Option<Seq>) {
        if end != self.visible_end {
            self.dwell.forget();
            self.visible_end = end;
        }
    }

    /// What a stop must carry to be about the turn running now, on this
    /// connection.
    fn stop_token(&self) -> Option<String> {
        let session = self.selected.as_ref()?;

        if self.connection != Connection::Online || !self.head {
            return None;
        }
        let status = self.mirror.status.as_ref()?;
        if status.phase == Phase::Stopping {
            return None;
        }

        Some(token(&[
            "stop",
            &self.generation.to_string(),
            session,
            &status.run.to_string(),
        ]))
    }

    /// The call the person is asked about: the one recorded whole, with
    /// everything it would be given, or nothing at all — a cut preview is
    /// nothing to consent to.
    fn asking(&self) -> Option<Asking> {
        let session = self.selected.as_ref()?;

        if self.connection != Connection::Online || !self.head {
            return None;
        }
        let question = self.mirror.question.as_ref()?;
        if self.answered.as_deref() == Some(question.call.as_str()) {
            return None;
        }
        let called = self.mirror.history().waiting(&question.call)?;
        let call = called.call();
        let loads = loads_text(&question.loads);
        let token = token(&[
            "ask",
            &self.generation.to_string(),
            &self.head_next.to_string(),
            session,
            &question.call,
            &question.why,
            &loads,
            &call.function.arguments,
        ]);

        Some(Asking {
            wire: question.call.clone(),
            out: QuestionOut {
                token,
                tool: call.function.name.clone(),
                arguments: call.function.arguments.clone(),
                why: question.why.clone(),
                loads,
            },
        })
    }

    /// The list, as every client of the owner's orders and words it.
    fn rows(&self) -> Vec<Row> {
        roster::list(self.briefs.values(), self.selected.as_deref())
            .into_iter()
            .map(|(depth, brief)| Row {
                id: brief.id.clone(),
                name: label(&self.briefs, &brief.id),
                depth,
                attention: attention(brief),
                summary: news(brief),
            })
            .collect()
    }

    fn state(
        &self,
        blocks: Vec<BlockOut>,
        question: Option<QuestionOut>,
        cut: bool,
        end: Option<(Seq, String)>,
    ) -> State {
        let seen = end.as_ref().map(|(seq, _)| *seq);
        let whole = self.mirror.history().whole();

        State {
            connection: self.connection.name(),
            selected: self.selected.clone(),
            sessions: self.rows(),
            known: self.briefs.keys().cloned().collect(),
            profiles: self.profiles.clone(),
            creating: self.creating.is_some(),
            ready: self.ready(),
            notice: self.notice.clone(),
            pending: self.pending.as_ref().map(|pending| PendingOut {
                session: pending.session.clone(),
                text: if pending.uncertain {
                    pending.text.clone()
                } else {
                    String::new()
                },
                uncertain: pending.uncertain,
            }),
            recovered: self.recovered.clone(),
            blocks,
            phase: self.phase().map(|phase| phase.label().to_owned()),
            stop_token: self.stop_token(),
            question,
            approval_waiting: self.phase() == Some(Phase::Approval) && self.answered.is_none(),
            older: self.older(),
            earlier_ready: self.older() && self.reading.is_none() && !cut && self.earlier_fits(),
            partial: cut || self.trimmed || !self.earlier_fits() || (self.capped && !whole),
            seen_seq: seen.map(|seq| seq.to_string()),
            seen_block: end.map(|(_, id)| id),
            seen_due: (seen == self.visible_end)
                .then(|| self.dwell.due())
                .flatten(),
        }
    }

    /// This exchange, as JSON, within [`ANSWER_MOST`]: the blocks are what
    /// gives way, oldest first, so that what is happening now is what a page
    /// is told.
    fn encode(&mut self, recorded: Vec<(String, String)>) -> Vec<u8> {
        let up = self.drain();
        let submitted = std::mem::take(&mut self.submitted);
        let refused = self.refused.take();
        let question = self.asking().map(|asking| asking.out);
        let asked = match &question {
            Some(question) => serde_json::to_vec(question).map_or(0, |bytes| bytes.len()),
            None => 2,
        };
        let bare = self.state(Vec::new(), None, false, None);
        let base = serde_json::to_vec(&Answer {
            up: Vec::new(),
            state: bare,
            recorded: &recorded,
            submitted,
            refused: None,
            reconnect: false,
        })
        .map_or(ANSWER_MOST, |bytes| bytes.len());

        let mut budget = ANSWER_MOST
            .saturating_sub(base)
            .saturating_sub(asked)
            .saturating_sub(128);

        loop {
            let (blocks, cut) = project(&self.mirror, budget);
            let end = self.shown_end(&blocks);
            let seq = end.as_ref().map(|(seq, _)| *seq);
            let state = self.state(blocks, question.clone(), cut, end);
            let mut answer = Answer {
                up: up.clone(),
                state,
                recorded: &recorded,
                submitted,
                refused: refused.clone(),
                reconnect: self.reconnect(),
            };
            let Ok(bytes) = serde_json::to_vec(&answer) else {
                return b"{}".to_vec();
            };

            if bytes.len() <= ANSWER_MOST {
                self.projection_cut = cut;
                self.watch_end(seq);
                return bytes;
            }
            if budget == 0 {
                // Keep the exchange itself (including a prompt or refusal),
                // not a cut approval or a partial roster passed off as whole.
                answer.state.blocks.clear();
                answer.state.question = None;
                answer.state.sessions.clear();
                answer.state.profiles.clear();
                self.projection_cut = true;
                answer.state.earlier_ready = false;
                answer.state.partial = true;
                self.watch_end(None);
                answer.state.seen_seq = None;
                answer.state.seen_block = None;
                answer.state.seen_due = None;
                answer.state.notice = Some("session details exceed this page's size limit".into());

                return serde_json::to_vec(&answer).unwrap_or_default();
            }
            budget /= 2;
        }
    }

    /// Whether a page should connect.
    fn reconnect(&self) -> bool {
        self.connection == Connection::Offline
    }

    /// What the owner said of itself, and how that leaves the connection.
    fn settle(&mut self) {
        self.connection = if !self.connected {
            Connection::Offline
        } else {
            match (self.hello, self.watched) {
                (Hello::Else(_), _) => Connection::Incompatible,
                (Hello::Spoken, true) => Connection::Online,
                _ => Connection::Connecting,
            }
        };
    }

    fn send(&mut self, up: Up) {
        self.up.push_back(up);
    }

    /// The lines to send now: one write at a time is the page's.
    fn drain(&mut self) -> Vec<String> {
        let mut lines = Vec::new();

        while lines.len() < UP_MOST {
            let Some(up) = self.up.pop_front() else {
                break;
            };
            if let Ok(line) = serde_json::to_string(&up) {
                lines.push(line);
            }
        }

        lines
    }
}

/// What a session's end is to a person, in a word.
fn attention(brief: &Brief) -> &'static str {
    match brief.attention() {
        Attention::Asking => "asking",
        Attention::Failed => "failed",
        Attention::Unseen => "unseen",
        Attention::Running => "running",
        Attention::Idle => "idle",
    }
}

/// Every input a call would be given, frozen: what it is, and how much.
fn loads_text(loads: &[Load]) -> String {
    let lines: Vec<String> = loads
        .iter()
        .map(|load| {
            let value = &load.value;
            let kind = match value.kind {
                ValueKind::Bytes => "bytes",
                ValueKind::Json => "json",
            };
            let mut says = format!("{} ← {} · {} {}", load.slot, load.name, value.bytes, kind);

            if let Some(media) = &value.media {
                says.push_str(" · ");
                says.push_str(media);
            }
            if let Some(lines) = value.lines {
                says.push_str(&format!(" · {lines} lines"));
            }
            if value.partial {
                says.push_str(" · partial");
            }
            says
        })
        .collect();

    lines.join("\n")
}

/// A name for a control, from everything that makes it the one showing now.
///
/// It is no secret and no signature: it is how a page's click on a control
/// it drew earlier, on another connection or another call, is not taken for
/// consent to this one.
fn token(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;

    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        hash ^= 0x1f;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }

    format!("{hash:016x}")
}

/// What a refusal or a failure says, in one line a person reads.
fn one_line(error: &str) -> String {
    let words: Vec<&str> = error.lines().map(str::trim).collect();

    words.join(" · ")
}

/// A line of the owner's without the line feeds its framing may have left.
fn trimmed(mut bytes: &[u8]) -> &[u8] {
    while let [rest @ .., b'\n' | b'\r'] = bytes {
        bytes = rest;
    }

    bytes
}

#[cfg(test)]
mod bounds {
    use super::WindowBytes;

    #[test]
    fn a_batch_counts_until_its_last_record_leaves_the_window() {
        let mut bytes = WindowBytes::default();
        bytes.add(4, 6);
        bytes.add(5, 4);
        assert_eq!(bytes.fit(3, 10), 3);
        assert_eq!(bytes.total, 10);

        assert_eq!(bytes.fit(3, 9), 5);
        assert_eq!(bytes.total, 4);
        assert_eq!(bytes.fit(6, 9), 6);
        assert_eq!(bytes.total, 0);
    }
}
