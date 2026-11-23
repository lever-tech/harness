//! One page's view of the owner's sessions, as values.
//!
//! This is the browser's half of the web client and nothing more: it holds the
//! state a page cannot work out for itself (the roster, the window of one
//! session, what a prompt in flight may have done) and answers every action with
//! the lines to send and the state to render. It reads no clock, touches no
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
    action::Action,
    state::{QuestionOut, Recovered, Refused},
};
use lh_session::{
    protocol::{Mirror, Up},
    record::Seq,
    roster::Brief,
};
use lh_view::dwell::Dwell;
use std::collections::{BTreeMap, VecDeque};

mod actions;
mod connection;
mod render;
mod stream;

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
    /// Local offset from UTC supplied by the page on connect.
    utc_offset_seconds: i32,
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
            utc_offset_seconds: 0,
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
            Action::Connect {
                client,
                utc_offset_seconds,
            } => self.connect(&client, utc_offset_seconds),
            Action::Lost => self.lost(),
            Action::Select { session } => self.select(session),
            Action::Profiles => self.profiles(),
            Action::Create { profile, directory } => self.create(profile, directory),
            Action::Send { session, text } => self.send_prompt(&session, text),
            Action::Stop { session, token } => self.stop(&session, &token),
            Action::Continue { session, token } => self.continue_turn(&session, &token),
            Action::Answer {
                session,
                token,
                allow,
                note,
            } => self.answer(&session, &token, allow, note),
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
