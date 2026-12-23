//! One page's view of the owner's sessions, as values.
//!
//! This is the browser's half of the web client and nothing more: it holds the
//! state a page cannot work out for itself (the roster, a bounded LRU of hot
//! session mirrors, what a prompt in flight may have done) and answers every
//! action with the lines to send and the state to render. It reads no clock,
//! touches no socket and parses no protocol in the page: time arrives with
//! what the page says is in sight, and the owner's lines arrive as they came.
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
    state::{Answer, Ask, ConflictOut, DraftOut, QuestionOut, Recovered, Refused, Returned},
};
use lh_client::{
    mirror::{Mirror, Pending},
    protocol::{Loadable, Offer, Recalled, Up},
    record::Seq,
    roster::Brief,
};
use lh_core::time::Wall;
use lh_front::notify::Ring;
use lh_view::{alert::Alerts, command::Command, page::Zoom, settings::Picks};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

mod actions;
pub mod commands;
mod connection;
mod notice;
mod render;
mod stream;

/// Records one session's window keeps, live and read back alike.
pub const RECORDS_MOST: usize = 512;
/// Total encoded wire bytes retained across all hot mirrors in this page.
pub const HISTORY_MOST: usize = 128 * 1024 * 1024;
/// Maximum sessions kept hot in the bounded LRU for instant switching.
pub const HOT_MIRRORS: usize = 6;
/// Lines of the owner's one answer carries: one write at a time is the
/// page's, and this bounds what one exchange can put in its hand.
pub const UP_MOST: usize = 32;
/// The most choices one ask offers.
pub const CHOICES_MOST: usize = 256;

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

/// One hot session held in the coordinator's bounded LRU.
struct HotMirror {
    mirror: Mirror,
    /// Monotonic tick when this session was last selected.
    last_used: u64,
    /// The person asked for records before the window.
    further: bool,
    /// The most recent exchange could not show the history it held.
    projection_cut: bool,
    /// The latest `done` whose footer made it into the last exchange.
    visible_end: Option<Seq>,
    /// The rendered block id of `visible_end`, reused when blocks are not dirty.
    visible_end_id: Option<String>,
    /// Queued input ids this page asked to withdraw, so their text returns to the draft.
    withdrawing: BTreeSet<u64>,
}

impl HotMirror {
    fn new(session: String, last_used: u64, pool_bytes: usize) -> Self {
        Self {
            mirror: Mirror::new(session).bounded(RECORDS_MOST, pool_bytes),
            last_used,
            further: false,
            projection_cut: false,
            visible_end: None,
            visible_end_id: None,
            withdrawing: BTreeSet::new(),
        }
    }
}

/// A file a page is sending: what the owner answers under the tag the page
/// The question a person is asked, with the session and call the answer
/// must carry.
struct Asking {
    session: String,
    wire: String,
    out: QuestionOut,
}

/// What a session not made yet is to be: what the person last chose to run
/// on, and where its shells run, each the owner's own while it holds nothing.
#[derive(Default)]
struct Fresh {
    /// Kept from one session to the next.
    picks: Picks,
    /// Where each shell runs, under its name, as `lh --shell NAME=VALUE`
    /// gives it: the `Create` carries these.
    shells: BTreeMap<String, String>,
}

/// One exchange: what it came to, for a client in this process, and the same
/// as the JSON a page reads, whose size is what bounded it.
pub struct Exchange {
    pub answer: Answer,
    pub bytes: Vec<u8>,
}

/// One page's coordinator.
pub struct Coordinator {
    /// Who this page's prompts are from, as it said in its `connect`.
    client: Option<String>,
    /// Local offset from UTC supplied by the page on connect.
    utc_offset_seconds: i32,
    /// Optional wall clock milliseconds supplied by the page for cache warmth.
    wall_ms: Option<Wall>,
    /// When the page last said what it was looking at, on its own clock:
    /// what a reset is counted from.
    now_ms: Option<u64>,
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
    /// Active approvals across the session tree, in arrival order.
    approvals: lh_client::approvals::Approvals,
    /// The approval the person stepped to, as the session that asks and the
    /// call it asks about, so that the queue stays where they put it.
    review_focus: Option<(String, String)>,
    selected: Option<String>,
    /// Session shown before the current one, for `Action::Before`.
    previous_selected: Option<String>,
    /// Bounded LRU of hot mirrors, sharing [`Self::pool_bytes`].
    mirrors: BTreeMap<String, HotMirror>,
    mirror_tick: u64,
    pool_bytes: usize,
    /// Fallback empty mirror when no session is selected.
    empty_mirror: Mirror,
    /// How much of the conversation shows; it opens at [`Zoom::default`].
    zoom: Zoom,
    profiles: Vec<Offer>,
    profiles_tag: Option<u64>,
    /// The connection generation the profiles were last read for: one
    /// background read is made for each, and none asks the person anything.
    profiles_for: Option<u64>,
    creating: Option<u64>,
    /// What the session the next send makes is to be.
    fresh: Fresh,
    /// The tag of the `Create` the choices in `fresh` went with.
    made_fresh: Option<u64>,
    /// Files loadable as `@MOUNT/PATH` for `loadable_profile`.
    loadable: Vec<Loadable>,
    loadable_profile: Option<String>,
    loadable_tag: Option<u64>,
    /// The files of the profile on screen changed: they are told again.
    loadable_dirty: bool,
    /// The command whose choices the reply to this tag brings.
    asking: Option<(u64, &'static Command)>,
    /// The prompts written before that the last recall offered.
    recall: Vec<Recalled>,
    /// In-flight `Up::Warm` tag.
    warming_tag: Option<u64>,
    /// Dirty flags: only changed heavy sections are serialized into `State`.
    roster_dirty: bool,
    blocks_dirty: bool,
    profiles_dirty: bool,
    /// The notices said since the last answer went out.
    notices_dirty: bool,
    /// What the status slot says, and how it reads.
    notice: Option<notice::Notice>,
    /// The notices said, oldest first: what is read again on demand.
    notices: notice::Log,
    /// The needs that have begun and not rung.
    alerts: Alerts,
    /// The ring the next answer says.
    ring: Option<Ring>,
    /// A prompt whose session departed while [`Self::recovered`] was already
    /// occupied: stays pending/uncertain until the person clears `recovered`.
    stranded: Option<(String, Pending)>,
    /// A prompt whose session left the list before anything settled it: its
    /// text is the person's, and whether it arrived is not this page's to say.
    recovered: Option<Recovered>,
    /// A stop went out and nothing says the turn heard it.
    stopping: bool,
    /// This page's own number for what it sends: only grows, so the session
    /// takes one twice as one.
    key: u64,
    /// This page's number for what it asks that is answered by one.
    tag: u64,
    up: VecDeque<Up>,
    submitted: bool,
    refused: Option<Refused>,
    returned: Option<Returned>,
    /// The tag of this page's ask to go back before a point of a session's
    /// timeline, that session and the point, and the prompt that stood there:
    /// given back to the draft once the session went back to that point, and
    /// let go where the ask failed.
    rewinding: Option<(u64, String, Seq, String)>,
    /// Per-session staged and in-flight uploads, shared with the terminal view.
    tray: lh_view::attachments::Tray,
    /// The tag the next answer carries for the file a page is to upload.
    upload_tag: Option<u64>,
    /// What a command asks the person, for the next answer.
    ask: Option<Ask>,
    /// Text for the draft at its caret, for the next answer.
    insert: Option<String>,
    /// The drafts the owner holds, by session, as the page is to be told
    /// them: another connection's only for the session shown, and this
    /// page's own wherever it is.
    drafts: BTreeMap<String, DraftOut>,
    /// The drafts the owner holds where this page's save was written from
    /// another one, by session: the page joins the two and saves the join.
    conflicts: BTreeMap<String, ConflictOut>,
    /// The sessions whose saves the owner did not keep, by session: what is
    /// typed there is the page's still, and goes again.
    draft_failed: BTreeSet<String>,
    /// The tag of each session's draft save the owner has not answered yet.
    drafting: BTreeMap<String, u64>,
}

impl Default for Coordinator {
    fn default() -> Self {
        Self {
            client: None,
            utc_offset_seconds: 0,
            wall_ms: None,
            now_ms: None,
            connection: Connection::Offline,
            connected: false,
            hello: Hello::Unknown,
            generation: 0,
            watched: false,
            snapshot: false,
            briefs: BTreeMap::new(),
            approvals: lh_client::approvals::Approvals::default(),
            review_focus: None,
            selected: None,
            previous_selected: None,
            mirrors: BTreeMap::new(),
            mirror_tick: 0,
            pool_bytes: HISTORY_MOST,
            empty_mirror: Mirror::new(""),
            zoom: Zoom::default(),
            profiles: Vec::new(),
            profiles_tag: None,
            profiles_for: None,
            creating: None,
            loadable: Vec::new(),
            loadable_profile: None,
            loadable_tag: None,
            loadable_dirty: true,
            asking: None,
            fresh: Fresh::default(),
            made_fresh: None,
            recall: Vec::new(),
            warming_tag: None,
            roster_dirty: true,
            blocks_dirty: true,
            profiles_dirty: true,
            notice: None,
            notices: notice::Log::default(),
            notices_dirty: false,
            alerts: Alerts::default(),
            ring: None,
            stranded: None,
            recovered: None,
            stopping: false,
            key: 0,
            tag: 0,
            up: VecDeque::new(),
            submitted: false,
            refused: None,
            returned: None,
            rewinding: None,
            tray: lh_view::attachments::Tray::new(),
            upload_tag: None,
            ask: None,
            insert: None,
            drafts: BTreeMap::new(),
            conflicts: BTreeMap::new(),
            draft_failed: BTreeSet::new(),
            drafting: BTreeMap::new(),
        }
    }
}

impl Coordinator {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(crate) fn with_pool_bytes(pool_bytes: usize) -> Self {
        Self {
            pool_bytes,
            ..Self::default()
        }
    }

    /// Takes one framed input and answers what follows it: the lines to
    /// send and the state to render, as UTF-8 JSON. `None` where the bytes
    /// are not a known frame or page action. An unrecognized owner line
    /// does not apply anything, but still returns the current state.
    pub fn take(&mut self, input: &[u8]) -> Option<Exchange> {
        let (frame, rest) = input.split_first()?;

        match *frame {
            b'!' => {
                let action: Action = serde_json::from_slice(rest).ok()?;
                Some(self.apply(action))
            }
            b'+' => Some(match serde_json::from_slice(trimmed(rest)) {
                Ok(down) => self.receive(down, rest.len()),
                Err(_) => {
                    if self.connected && !matches!(self.hello, Hello::Else(_)) {
                        self.tell_problem("the page could not read a line from the owner");
                    }
                    self.encode(Vec::new())
                }
            }),
            _ => None,
        }
    }

    /// Applies one decoded page action and returns the encoded JSON answer.
    pub fn apply(&mut self, action: Action) -> Exchange {
        self.submitted = false;
        if action.is_intent() {
            self.notice = None;
        }
        let moment = action.moment();

        match action {
            Action::Connect {
                client,
                utc_offset_seconds,
                wall_ms,
            } => self.connect(&client, utc_offset_seconds, wall_ms),
            Action::Lost => self.lost(),
            Action::Select { session } => self.select(session),
            Action::Profiles => self.profiles(),
            Action::Create => self.create(),
            Action::Send { session, text } => self.send_prompt(&session, text),
            Action::Draft {
                session,
                text,
                caret,
                from,
            } => self.save_draft(&session, text, caret, from),
            Action::StartUpload { session, name } => self.start_upload(&session, &name),
            Action::CancelUpload { tag } => self.cancel_upload(tag),
            Action::Detach { session, id, slot } => self.detach(&session, id.as_deref(), slot),
            Action::Stop { session, token } => self.stop(&session, &token),
            Action::Answer {
                session,
                token,
                allow,
                note,
            } => self.answer(&session, &token, allow, note),
            Action::Review {
                session,
                token,
                way,
            } => self.review(&session, &token, way),
            Action::Steer { session } => self.steer(&session),
            Action::Rewind { session, block } => self.rewind_block(&session, &block),
            Action::Earlier { session } => self.earlier(&session),
            Action::RetryPrompt => self.retry(),
            Action::DismissRecovered => self.dismiss_recovered(),
            Action::Sight {
                session,
                seq,
                wall_ms,
                away,
                notify,
                ..
            } => {
                if let Some(wall_ms) = wall_ms {
                    self.wall_ms = Some(wall_ms);
                }
                match moment {
                    Some(now_ms) => {
                        self.now_ms = Some(now_ms);
                        self.sight(session, seq, now_ms);
                        self.alert(now_ms, away, notify);
                    }
                    None => self.tell_problem("the page sent a time that is not one"),
                }
            }
            Action::Run { name, arg } => self.run(&name, arg),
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

    fn current(&self) -> Option<&HotMirror> {
        self.selected.as_deref().and_then(|id| self.mirrors.get(id))
    }

    fn current_mut(&mut self) -> Option<&mut HotMirror> {
        let id = self.selected.as_deref()?;
        self.mirrors.get_mut(id)
    }

    fn current_mirror(&self) -> &Mirror {
        self.current().map_or(&self.empty_mirror, |hot| &hot.mirror)
    }

    /// The one unresolved prompt of this page, wherever it is held.
    fn pending(&self) -> Option<(&str, &Pending)> {
        if let Some((session, pending)) = self.stranded.as_ref() {
            return Some((session.as_str(), pending));
        }

        self.mirrors.values().find_map(|hot| {
            hot.mirror
                .pending()
                .map(|pending| (hot.mirror.session(), pending))
        })
    }

    /// Total encoded bytes held across all hot mirrors.
    fn total_window_bytes(&self) -> usize {
        self.mirrors
            .values()
            .map(|hot| hot.mirror.window_bytes())
            .sum()
    }

    /// Enforces the pooled `WindowBytes` budget across all hot mirrors:
    /// evicts or trims the least-recently-used inactive mirrors first, then
    /// trims the active mirror only if needed.
    fn enforce_pool_budget(&mut self) {
        while self.total_window_bytes() > self.pool_bytes {
            let inactive = self
                .mirrors
                .iter()
                .filter(|(id, hot)| {
                    self.selected.as_deref() != Some(id.as_str()) && hot.mirror.window_bytes() > 0
                })
                .min_by_key(|(_, hot)| hot.last_used)
                .map(|(id, hot)| (id.clone(), hot.mirror.pending().is_some()));

            match inactive {
                Some((id, false)) => {
                    self.mirrors.remove(&id);
                    self.send(Up::Leave { session: id });
                }
                Some((id, true)) => {
                    if let Some(hot) = self.mirrors.get_mut(&id) {
                        hot.mirror.trim(0);
                    }
                }
                None => {
                    let budget = self.pool_bytes;
                    let shrunk = self
                        .current_mut()
                        .is_some_and(|hot| hot.mirror.trim(budget));
                    if shrunk {
                        self.blocks_dirty = true;
                    } else {
                        break;
                    }
                }
            }
        }
    }

    /// The session shown has said where its records begin: it could take a
    /// draft now. Not a transport flag.
    fn ready(&self) -> bool {
        self.connection == Connection::Online && self.shown()
    }

    /// The session shown has said nothing: the window begins where the log
    /// does, and no turn has begun in it. A head whose records are still to
    /// come begins past the log's own first record, and a log gone back
    /// before its first turn still holds it: neither is a session that said
    /// nothing.
    fn blank(&self) -> bool {
        self.ready()
            && !self.older()
            && self
                .current()
                .is_some_and(|hot| hot.mirror.glance.turns == 0)
    }

    /// The session shown has sent its own glance. Until it does, the empty
    /// mirror stands in and says of a session with shells that it has none.
    fn shown(&self) -> bool {
        self.current()
            .is_some_and(|hot| hot.mirror.head().is_some())
    }

    /// There are records before the window shown.
    fn older(&self) -> bool {
        self.ready() && self.current_mirror().history().first() > 0
    }

    fn earlier_fits(&self) -> bool {
        self.current().is_some_and(|hot| hot.mirror.earlier_fits())
    }
}

/// A line of the owner's without the line feeds its framing may have left.
fn trimmed(mut bytes: &[u8]) -> &[u8] {
    while let [rest @ .., b'\n' | b'\r'] = bytes {
        bytes = rest;
    }

    bytes
}
