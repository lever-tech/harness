//! A person's sessions, and the one they work in.
//!
//! A surface hands in what happened and paints the screen that comes out.
//! It never decides what a key means, what is asked of the owner, or when a
//! question may be answered: a terminal and a page cannot differ in that.
mod along;
mod attachments;
mod border;
mod connection;
mod copying;
mod keys;
mod menus;
mod mouse;
mod notice;
mod recall;
mod review;
mod search;
mod select;
mod sessions;
mod start;
mod view;

use crate::{
    command::{Action, COMMANDS, Focus, Way},
    composer_paint,
    keys::{Fault, Keymap, Pending},
    outline::{Part as OutlinePart, Shape},
    page::{
        self, Zoom,
        lines::{
            Env, Lines,
            live::{self, Above, Live, Waiting},
        },
    },
    paint, roster, selection,
};
use lh_core::{
    conversation::{Call, Message},
    policy::Approval,
    status::Phase,
    value::Load,
};
use lh_front::keys::{Key, MouseKind};
use lh_front::{Line, border::Part, line::Style};
use lh_session::{
    approvals::{Approvals, relative_child},
    history::{Called, Kind},
    protocol::{Down, Event, Offer, Up},
    record::{Entry, Seq, Source},
    roster::{Attention, Brief},
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
};
use view::View;

/// How long after the last edit what is typed is saved to the owner: the
/// most a client that dies, or a machine that goes, can lose. A view left
/// for another, and a client leaving, save at once. A page holds the same
/// bound, in its own hand.
pub const SAVE_MS: u64 = 300;

/// How long a save the owner refused waits before it is tried again, and how
/// many times it is tried: twice as long each time, so that a client is not
/// asking a thousand times a second for what the owner will not take. A page
/// holds the same bound, in its own hand.
pub const BACKOFF_MS: u64 = 1_000;
pub const TRIES: u32 = 5;
/// The window in which a second `esc` makes the rewind gesture. It is the
/// window of the keys the surface decoded: a terminal holds a lone `esc`
/// back for a moment of its own first, so the person's real budget is this
/// much minus that wait, and the gesture is deliberately generous.
const ESC_MS: u64 = 400;

/// The window in which a second idle Ctrl+C leaves, as a second `esc` does
/// the timeline: Ctrl+C with nothing left to unwind arms the leaving, and a
/// second within this span spends it.
const CTRL_C_MS: u64 = 400;

/// How close behind a key the same one is the one key held down, where the
/// terminal reports no event types of its own: a held key repeats well inside
/// this span, and a person presses again well outside it.
const HOLD_MS: u64 = 100;

/// What happened, as a surface saw it.
#[allow(clippy::large_enum_variant)]
pub enum Occurrence {
    Key(Key),
    /// Text put in at once: never a command, never a send.
    Paste(String),
    /// A primary press, drag or release, or a wheel step, on a surface cell.
    Mouse {
        kind: MouseKind,
        column: u16,
        row: u16,
    },
    Resize {
        width: u16,
        height: u16,
    },
    /// The surface is where the person looks, or no longer is: a terminal
    /// that got or lost the focus, a page shown or hidden.
    Focused(bool),
    /// A time `due` named has come.
    Due,
    /// A message from the owner of the sessions.
    Down(Down),
    /// The connection to the owner went; or, with words, an attempt to
    /// have one again failed for that reason.
    Lost(Option<String>),
    /// The surface is connected again, as the same client.
    /// Local session analytics finished computing.
    Stats(std::result::Result<lh_session::stats::StatsReport, String>),
    Found,
    /// The person's editor is closed: the draft as they left it there, or
    /// why there is none.
    Edited(Result<String, String>),
    /// The person's editor closed after editing the session's conversation.
    ContextEdited(ContextEdit),
    /// A local OS clipboard read finished on a background worker.
    Clipboard {
        id: u64,
        session: String,
        outcome: ClipboardOutcome,
    },
    /// A local file read (`/attach` or remote media drop probe) finished.
    LocalFile {
        id: u64,
        session: String,
        result: Result<LocalFile, String>,
        note: Option<String>,
    },
    /// A remote media drop probe found no local supported media file: paste as text.
    PasteFallback {
        id: u64,
        text: String,
    },
}

/// What a local OS clipboard read produced.
#[derive(Debug, PartialEq, Eq)]
pub enum ClipboardOutcome {
    /// Raw media bytes (PNG, JPEG, WebP, GIF, PDF) encoded as standard base64.
    Media { ext: String, data: String },
    /// A single local file copied on the desktop, read and base64-encoded.
    File(LocalFile),
    /// Plain UTF-8 text.
    Text(String),
    /// Nothing usable on the clipboard.
    Empty,
    /// Reading the clipboard failed or exceeded limits.
    Error(String),
}

/// A local file read from the client machine, ready for `Up::Upload`.
#[derive(Debug, PartialEq, Eq)]
pub struct LocalFile {
    pub name: String,
    /// Standard base64-encoded bytes.
    pub data: String,
}

/// The outcome of editing a session's conversation in the person's own editor.
#[derive(Debug)]
pub enum ContextEdit {
    /// Apply the edited conversation at `base_seq`.
    Apply {
        session: String,
        base_seq: Seq,
        entries: Vec<Entry>,
        summary: String,
    },
    /// Left unchanged or cleared to cancel.
    Cancelled,
    /// The editor failed to run or be read.
    Failed(String),
}

/// What the surface is to do.
#[derive(Debug, PartialEq)]
pub enum Intent {
    Send(Up),
    /// A question has just come up. Forget what was typed before it is
    /// shown: no key pressed earlier may answer it.
    DiscardInput,
    /// Tell the person that a session began to need them while they looked away.
    Notify(String),
    /// Put text the person selected on the clipboard: a block's fully opened
    /// text, or what a drag across the history crossed.
    Copy(String),
    /// Give the draft to the person's own editor. `Edited` answers.
    Edit(String),
    /// Give the session's active context to the person's own editor.
    /// `ContextEdited` answers.
    EditContext {
        session: String,
        base_seq: Seq,
        slots: Vec<(Source, Message)>,
    },
    /// Show a text in the person's own editor. What they do to it there
    /// is not kept; `Edited` answers only when the editor failed.
    Read(String),
    /// Read an image, single file, or plain text from the local OS clipboard.
    /// `Occurrence::Clipboard` answers.
    ReadClipboard {
        id: u64,
        session: String,
    },
    /// Read a local file on the client machine for upload.
    /// `Occurrence::LocalFile` answers.
    ReadFile {
        id: u64,
        session: String,
        path: String,
    },
    /// Probe whether `path` is an existing local supported media file on a
    /// remote (`--host`) client. `Occurrence::LocalFile` or `PasteFallback` answers.
    ProbeMediaPaste {
        id: u64,
        session: String,
        path: String,
        raw: String,
    },
    /// Connect to the owner again as the same client. `Found` answers, or
    /// `Lost` with the reason.
    Connect,
    /// End the client. The session goes on.
    /// Compute local session analytics (`lh stats`) for an optional query.
    Stats(String),
    Quit,
}

/// What to show: one line a row, top to bottom, and where the caret is.
pub struct Screen {
    /// The shown session and how it stands, including other sessions that need attention.
    pub title: String,
    pub lines: Vec<Line>,
    /// Row and column, from 0.
    pub caret: Option<(u16, u16)>,
}

/// Where and when a client began: what a session it makes starts with,
/// and what its clock counts from.
#[derive(Clone, Debug, Default)]
pub struct Origin {
    /// The directory a new session works from, on the owner's machine.
    pub directory: String,
    /// Where each of its shells runs, as the client was told: the target of
    /// the shell a name names, or of the profile's first shell when it names
    /// none. Empty, every shell runs where its record says.
    pub shells: Vec<(Option<String>, String)>,
    /// In a new session every call is allowed, and no rule is consulted.
    pub auto: bool,
    /// What the program calls itself, with its version: shown with its
    /// mark at the top of a conversation. Empty, neither is.
    pub program: String,
    /// What the border of the draft says of the session at its right, in
    /// this order.
    pub border: Vec<Part>,
    /// The time, in milliseconds since 1970, at which the clock `handle`
    /// and `screen` are given read 0.
    pub started_unix_ms: u64,
    /// Whether this client is attached to a remote daemon (`--host`), so local
    /// client paths do not exist on the daemon's host.
    pub remote: bool,
}

pub struct App {
    /// The session on screen.
    view: View,
    /// How much of every session shows.
    zoom: Zoom,
    /// The level this client opens at, as its own file said: what the
    /// border's `zoom` part says the person is not seeing.
    usual: Zoom,
    /// Those shown before, each as it was left, by id.
    hidden: BTreeMap<String, View>,
    /// The session on screen was put away: it is left for good.
    orphan: bool,
    /// How many times a session was left for another: the order in which
    /// those not on screen were left.
    leavings: u64,
    /// Every session the owner has, by id.
    briefs: BTreeMap<String, Brief>,
    /// Active approvals across the session tree, in arrival order.
    approvals: Approvals,
    /// The owner was asked for its whole list and has not answered yet: the
    /// next `Briefs` is all of it, and what it leaves out is gone.
    watching: bool,
    /// The profiles the owner lists a person may choose from, and whether it
    /// has said: one profile is no choice, and none listed yet is unknown.
    profiles: Vec<Offer>,
    profiles_known: bool,
    origin: Origin,
    /// Who this client's prompts are from, as it said in its `Hello`.
    client: String,
    keymap: Keymap,
    pending: Pending,
    /// The clock reading of the last lone `esc` in the draft, while a second
    /// one within `ESC_MS` opens the timeline. Any other key, a paste, a press,
    /// or a change of where the keys go ends it.
    last_esc: Option<u64>,
    /// The clock reading of the last Ctrl+C that found nothing to unwind,
    /// while a second within `CTRL_C_MS` is the leaving. Any other key, a
    /// paste, a press, or a change of where the keys go ends it.
    last_ctrl_c: Option<u64>,
    /// The vertical key that came last and its clock reading, while the same
    /// key again within `HOLD_MS` is that key still held down: what a terminal
    /// that reports no event types of its own cannot say.
    holding: Option<(Key, u64)>,
    /// The dispatch in progress began with a Ctrl+C key. Only such a press
    /// arms or spends the leaving: a `/stop` run from a menu finds nothing
    /// to unwind too, and is no half of the gesture.
    via_ctrl_c: bool,
    /// The menu surface, a stage on top of the one it was opened from. The
    /// last is the one shown, and it has the keys.
    menus: Vec<menus::Stage>,
    /// The request a waiting question asks about, read whole: which one it
    /// is, and how far in it is read. What it says is the owner's.
    review: Option<review::Review>,
    env: Env,
    width: u16,
    height: u16,
    /// The key of what was last sent to a session: the client's own, one
    /// count for all its sessions, and only growing.
    key: u64,
    tag: u64,
    /// The tag of each session's draft save the owner has not answered yet:
    /// a `Failed` for that tag is a save that was not kept, and goes again.
    writing: BTreeMap<String, u64>,
    /// When the last thing happened, on the clock `handle` is given.
    now_ms: u64,
    /// The session asked for under this tag, and not made yet.
    creating: Option<u64>,
    /// The delete asked for last, and the name it had then: only its own
    /// `Done` says that its files are gone.
    deleting: Option<(u64, String)>,
    /// Context snapshot requested for `$EDITOR`, awaiting `Down::Context`.
    fetching_context: Option<u64>,
    /// Context edit submitted via `Up::Edit`, awaiting `Down::Done` or `Down::Failed`.
    applying_edit: Option<(u64, String)>,
    /// The person can see the surface.
    focused: bool,
    /// Whether a session that begins to need them may ring.
    notify: bool,
    /// The first draft row on the last screen, below the border if any.
    editor_top: usize,
    /// The rows above history on the last screen, each with the fact it is.
    above: Vec<(selection::Band, Line)>,
    /// The rows below the history on the last screen: the strip, the draft's
    /// border and the draft's own rows.
    below: selection::Below,
    /// The screen row the rows below the history begin at.
    below_top: usize,
    /// The rows above history on the last screen.
    top_rows: usize,
    /// The rows of an open review on the last screen.
    review_rows: usize,
    /// The screen row and key of the pinned scrolled-over user prompt, if shown.
    sticky_prompt: Option<(usize, page::Key)>,
    /// The left badge's visible display columns on the last screen.
    badge: usize,
    /// The last thing said, while the status slot says it.
    notice: Option<notice::Notice>,
    /// When that leaves the status slot.
    notice_until: Option<u64>,
    /// The notices said, oldest first: what is read again on demand.
    notices: notice::Log,
    /// While there is no connection to the owner: what the person reads
    /// of it.
    lost: Option<String>,
    /// When to try for a connection again.
    again: Option<u64>,
    /// How many attempts in a row failed.
    tries: u32,
    /// How many times the connection came back: a prompt goes again once
    /// on each.
    connections: u64,
    /// The files a prompt can be sent with.
    along: along::Along,
    /// The prompts written before in any session, the oldest first: those
    /// a session took, and those dropped from a draft before one did.
    written: VecDeque<recall::Written>,
    /// What a line was last searched for and gone to by.
    sought: String,
    /// The pointer's gesture over the history: what a press armed, what a
    /// drag selects, and when the edge it is held past takes its next row.
    pointer: select::Pointer,
    /// Per-session staged and in-flight file attachments.
    tray: crate::attachments::Tray,
    /// In-flight client-local clipboard and file reads awaiting worker results.
    local_reads: attachments::LocalReads,
    /// Optional status notice to display once an upload under `tag` succeeds.
    upload_notes: BTreeMap<u64, String>,
    /// Monotonic counter for unnamed clipboard images (`clip-1.png`, ...).
    clip_seq: u64,
}

impl App {
    /// A view of `session` for a client that said it is `client`.
    pub fn new(
        session: String,
        client: String,
        origin: Origin,
        env: Env,
        width: u16,
        height: u16,
    ) -> Result<Self, Fault> {
        Ok(Self {
            view: View::new(session),
            zoom: Zoom::default(),
            usual: Zoom::default(),
            hidden: BTreeMap::new(),
            orphan: false,
            leavings: 0,
            briefs: BTreeMap::new(),
            approvals: Approvals::default(),
            watching: false,
            profiles: Vec::new(),
            profiles_known: false,
            origin,
            client,
            keymap: Keymap::new()?,
            pending: Pending::default(),
            last_esc: None,
            last_ctrl_c: None,
            holding: None,
            via_ctrl_c: false,
            menus: Vec::new(),
            review: None,
            env,
            width,
            height,
            key: 0,
            tag: 1,
            writing: BTreeMap::new(),
            now_ms: 0,
            creating: None,
            deleting: None,
            fetching_context: None,
            applying_edit: None,
            focused: true,
            notify: true,
            editor_top: 0,
            above: Vec::new(),
            below: selection::Below::default(),
            below_top: 0,
            top_rows: 0,
            review_rows: 0,
            sticky_prompt: None,
            badge: 0,
            notice: None,
            notice_until: None,
            notices: notice::Log::default(),
            lost: None,
            again: None,
            tries: 0,
            connections: 0,
            along: along::Along::default(),
            written: VecDeque::new(),
            sought: String::new(),
            pointer: select::Pointer::default(),
            tray: crate::attachments::Tray::new(),
            local_reads: attachments::LocalReads::default(),
            upload_notes: BTreeMap::new(),
            clip_seq: 0,
        })
    }

    /// The session on screen.
    pub fn session(&self) -> &str {
        &self.view.session
    }

    /// Take the keys of another command table, as the client was configured.
    pub fn set_keymap(&mut self, keymap: Keymap) {
        self.keymap = keymap;
        self.pending.clear();
        self.last_esc = None;
        self.last_ctrl_c = None;
    }

    /// Say whether a session that begins to need the person may ring.
    pub fn set_notify(&mut self, enabled: bool) {
        self.notify = enabled;
    }

    /// Show at `zoom`, and remember it as the way this client opens: the
    /// border says the level only when the person has moved off it.
    pub fn set_zoom(&mut self, zoom: Zoom) {
        self.zoom = zoom;
        self.usual = zoom;
    }

    /// What to ask of the owner first.
    pub fn open(&mut self) -> Vec<Intent> {
        self.watching = true;

        // What it offers to choose from is asked once, as the list is: one
        // profile, one effort or a shell that cannot move is no choice, and a
        // command to make one is not offered. Its answer is no `Done`, so its
        // tag is none of this client's own count.
        let mut intents = vec![
            Intent::Send(Up::Watch),
            Intent::Send(Up::Profiles { tag: 0 }),
            Intent::Send(Up::Recall { tag: 1 }),
        ];

        self.want(&mut intents);
        intents
    }

    /// How many profiles the owner lists a person may choose from, where it
    /// has said.
    pub(super) fn listed_profiles(&self) -> Option<usize> {
        self.profiles_known.then_some(self.profiles.len())
    }

    /// Sends the prompt the person gave on the way in, as if they had
    /// written it here first.
    pub fn begin(&mut self, prompt: String) -> Vec<Intent> {
        let mut intents = Vec::new();

        // One that may name files goes once the owner has listed them.
        let mentions = |word: &str| word.starts_with(along::SIGIL);
        let waits = prompt.split_whitespace().any(mentions);

        match self.view.composer.set(prompt) {
            Ok(()) if waits => self.along.waits = true,
            Ok(()) => self.act(Action::Send, &mut intents),
            Err(_) => self.tell_problem("not sent: that is too long for a prompt".into()),
        }
        intents
    }

    /// Takes what happened at `now_ms`, on the clock `screen` is given.
    pub fn handle(&mut self, occurrence: Occurrence, now_ms: u64) -> Vec<Intent> {
        self.expire(now_ms);
        self.now_ms = now_ms;

        let mut intents = Vec::new();
        let focus = self.focus();
        let asked = self
            .asking()
            .map(|(session, call)| (session.to_owned(), call.to_owned()));
        let shown = self.view.session.clone();

        // Any input cancels reading further back; what asks for it sets it again.
        if matches!(
            occurrence,
            Occurrence::Key(_) | Occurrence::Paste(_) | Occurrence::Mouse { .. }
        ) {
            self.view.fetch = view::Fetch::None;
        }

        match occurrence {
            Occurrence::Key(key) => {
                // A key is not part of a gesture: what the pointer held is
                // no longer what the person means.
                self.clear_pointer();
                self.key(key, &mut intents);
            }

            Occurrence::Paste(text) => {
                self.notice = None;
                // A text that arrives whole is no part of a sequence, of the
                // esc gesture, of the leaving or of a drag: each ends here.
                self.pending.clear();
                self.last_esc = None;
                self.last_ctrl_c = None;
                self.clear_pointer();

                match (self.focus(), self.menus.last_mut()) {
                    (Focus::Question, _) => {}
                    (_, Some(stage)) => stage.menu.paste(&text),
                    _ => {
                        if self.origin.remote
                            && let Some(path) = attachments::candidate_media_path(&text)
                        {
                            self.probe_media_paste(path, text, &mut intents);
                        } else if self.view.composer.paste(&text).is_err() {
                            self.tell_problem(
                                "that would put the draft over its size limit".into(),
                            );
                        }
                    }
                }
            }

            Occurrence::Mouse { kind, column, row } => {
                self.mouse(kind, column, row, now_ms, &mut intents);
            }

            Occurrence::Resize { width, height } => {
                self.width = width;
                self.height = height;
                // A gesture is a shape on the screen the press was made on:
                // the same point of the text is somewhere else now.
                self.clear_pointer();
            }

            Occurrence::Focused(focused) => {
                self.focused = focused;
                // A window that lost focus sends no press, drag or release:
                // the gesture under the button ended with it.
                if !focused {
                    self.clear_pointer();
                }
            }

            Occurrence::Stats(Ok(report)) => {
                self.menus.push(self.stats_menu(&report));
            }
            Occurrence::Stats(Err(error)) => {
                self.tell_problem(error);
            }
            Occurrence::Due => {}

            Occurrence::Down(down) => self.down(down, now_ms, &mut intents),

            Occurrence::Lost(why) => self.lose(why, now_ms),

            Occurrence::Found => self.find(&mut intents),

            Occurrence::Edited(edited) => {
                self.pending.clear();
                self.last_esc = None;
                self.last_ctrl_c = None;
                // The editor had the screen: what the pointer held went with it.
                self.clear_pointer();
                self.edited(edited);
            }

            Occurrence::ContextEdited(outcome) => {
                self.pending.clear();
                self.last_esc = None;
                self.last_ctrl_c = None;
                self.clear_pointer();
                match outcome {
                    ContextEdit::Apply {
                        session,
                        base_seq,
                        entries,
                        summary,
                    } => {
                        if self.lost.is_some() {
                            self.tell_problem(
                                "not edited: there is no connection to lh yet".into(),
                            );
                        } else {
                            self.tag += 1;
                            self.applying_edit = Some((self.tag, summary));
                            intents.push(Intent::Send(Up::Edit {
                                tag: self.tag,
                                session,
                                base_seq,
                                entries,
                            }));
                        }
                    }
                    ContextEdit::Cancelled => {
                        self.tell("edit cancelled".into());
                    }
                    ContextEdit::Failed(why) => {
                        self.tell_problem(why);
                    }
                }
            }

            Occurrence::Clipboard {
                id,
                session,
                outcome,
            } => self.clipboard_read(id, session, outcome, &mut intents),

            Occurrence::LocalFile {
                id,
                session,
                result,
                note,
            } => self.local_file_read(id, session, result, note, &mut intents),

            Occurrence::PasteFallback { id, text } => self.paste_fallback(id, text),
        }

        // A drag held past an edge of the history takes one more row each
        // time it is due: the same clock that brought this occurrence.
        if self.pointer.due.is_some_and(|at| now_ms >= at) {
            self.step_edge(now_ms);
        }

        // New feedback gets this occurrence's clock, even if its words repeat.
        if self.notice.is_none() {
            self.notice_until = None;
        } else {
            self.notice_until
                .get_or_insert(now_ms.saturating_add(notice::NOTICE_MS));
        }

        if self.again.is_some_and(|at| now_ms >= at) {
            self.again = None;
            intents.push(Intent::Connect);
        }

        // Another session is on screen: where the person looks is part
        // of how they work.
        if self.view.session != shown {
            // The rows a gesture was anchored to belong to the session it
            // began in.
            self.clear_pointer();
            intents.push(Intent::Send(Up::Did {
                session: self.view.session.clone(),
                what: "shown".into(),
            }));
        }

        // Nothing more can be said to a question that is gone or no longer
        // in this session's subtree.
        let waiting_explain: Vec<(String, String)> = self
            .queued()
            .into_iter()
            .map(|q| (q.session.to_owned(), q.call_id.to_owned()))
            .collect();
        self.menus.retain(|stage| match &stage.kind {
            menus::StageKind::Explain { session, call } => waiting_explain
                .iter()
                .any(|(s, c)| s == session && c == call),
            _ => true,
        });

        if self.focus() != focus {
            self.pending.clear();
            self.last_esc = None;
            self.last_ctrl_c = None;
        }

        // A question that has just taken the keys takes none of those
        // typed before it was shown.
        let asking = self.asking();
        let asked_ref = asked
            .as_ref()
            .map(|(session, call)| (session.as_str(), call.as_str()));
        if asking.is_some() && asking != asked_ref {
            self.pending.clear();
            intents.push(Intent::DiscardInput);
        }

        // A review reads one question: another one, or none at all, is
        // not what it was opened for. A menu over it covers the rows, and
        // leaves what is read as it was.
        let stands = self
            .review
            .as_ref()
            .is_none_or(|review| review.stands(&self.view.session, self.waiting_target()));
        if !stands {
            self.review = None;
        }

        // What is typed and not on the owner's disk yet goes once the person
        // stops: a client that dies, or a machine that goes, loses only the
        // last few hundred milliseconds of it.
        self.keep(now_ms, false, &mut intents);

        self.regard(now_ms, &mut intents);
        self.want(&mut intents);
        intents
    }

    /// Saves the drafts whose time is up, or every draft with text when the
    /// person is going: nothing typed is left only in this client.
    pub fn flush(&mut self) -> Vec<Intent> {
        let mut intents = Vec::new();

        self.keep(self.now_ms, true, &mut intents);
        intents
    }

    /// Saves what is typed in every session held: the one on screen, and
    /// those kept for the way back.
    fn keep(&mut self, now_ms: u64, now: bool, intents: &mut Vec<Intent>) {
        // With no connection there is nowhere for a draft to go: it stays
        // whole where it is, and goes when one comes back. No time is left
        // standing for it either, or a client waiting on that time would find
        // it always past and never rest.
        if self.lost.is_some() && !now {
            for view in self.views() {
                view.draft.due = None;
            }

            return;
        }

        let mut saves = Vec::new();

        for view in self.views() {
            if let Some(save) = view.save_due(now_ms, now) {
                saves.push((view.session.clone(), save));
            }
        }

        for (session, save) in saves {
            self.tag += 1;
            self.writing.insert(session.clone(), self.tag);

            intents.push(Intent::Send(Up::Draft {
                tag: self.tag,
                session,
                text: save.text,
                caret: save.caret,
                from: save.from,
            }));
        }
    }

    /// Every draft with text is saved at once: a connection came back, and
    /// what was typed while there was none has a way to go now.
    fn resave(&mut self) {
        for view in self.views() {
            view.resave();
        }
    }

    /// When a draft of any session held falls due, if one does.
    fn draft_due(&self) -> Option<u64> {
        std::iter::once(&self.view)
            .chain(self.hidden.values())
            .filter_map(|view| view.draft.due)
            .min()
    }

    /// The screen at `now_ms`.
    pub fn screen(&mut self, now_ms: u64) -> Screen {
        self.expire(now_ms);
        self.now_ms = now_ms;
        self.sticky_prompt = None;

        let session = &self.view.session;
        let waiting = self.waiting_count();
        let label = self.label(session);
        let mut title = match self.briefs.get(session) {
            Some(brief) => format!("{label} · {}", roster::state(brief)),
            None => label,
        };
        if waiting > 0 {
            title = format!("({waiting}) {title}");
        }

        if !self.menus.is_empty() {
            // What the person should read stays in sight over the border of
            // the query — the draft's own border is not on the screen — and
            // so does a question that waits: neither takes the query the
            // person types in.
            let notice = self.saying().map(|(severity, text)| {
                Line::new(severity.style(), &text).clip(usize::from(self.width))
            });
            let waits = self.waits();

            if let Some(stage) = self.menus.last_mut() {
                stage.menu.indicate(waits);

                let (lines, caret) = stage.menu.screen(self.width, self.height, notice);

                return Screen {
                    title,
                    lines,
                    caret,
                };
            }
        }

        let (width, height) = (usize::from(self.width), usize::from(self.height));

        // The draft takes what it needs, up to a third of the screen.
        let (left, right) = self.badges(waiting);
        let draft = composer_paint::bottom(
            &mut self.view.composer,
            self.width,
            self.height,
            &left,
            &right,
        );
        // Optional one-row attachment strip directly above the composer border
        // (hidden when the session has no staged or arriving attachments).
        let strip = (height > draft.lines.len())
            .then(|| self.attachment_strip(width))
            .flatten();
        let strip_rows = usize::from(strip.is_some());

        // Consent is a transient header row. Feedback is not: it says its
        // piece on the draft's border, and takes no row of the history.
        // There is nothing between the transcript and the draft border
        // except an active strip.
        let above = height.saturating_sub(draft.lines.len() + strip_rows);
        let most = above.min(height / 2);
        let waiting_view = self.waiting_view();
        let live = Live::new(&self.view.mirror, self.view.mirror.status_ms());
        let facts = if self.review.is_some() {
            live.fault(width).into_iter().collect()
        } else {
            live.facts_with(width, waiting_view.as_ref())
        };

        // Fit faults before a full-height approval review so long reviews
        // never starve errors to zero rows.
        let review = self.review.is_some().then(|| {
            waiting_view.as_ref().map(|waiting| {
                let band = Above::review(waiting.call_id);
                let lines = Live::review(waiting, width);

                (band, lines)
            })
        });
        let (lines, read) = match (self.review.as_mut(), review.flatten()) {
            (Some(review), Some((band, review_lines))) => {
                let review_min = review_lines.len().min(most.div_ceil(2));
                let facts_cap = most.saturating_sub(review_min);
                let mut fitted = live::fit(facts, width, facts_cap, height / 3);
                let review_room = most.saturating_sub(fitted.len());
                let reading = review.region(review_lines, review_room);
                let read = reading.len();

                fitted.splice(0..0, reading.into_iter().map(|line| (band, line)));
                (fitted, read)
            }
            _ => (live::fit(facts, width, most, height / 3), 0),
        };
        self.review_rows = read;
        // Every row above the history says which fact it is, so a copy of it
        // holds that fact and never another that arrived beside it.
        let mut lines: Vec<(selection::Band, Line)> = lines
            .into_iter()
            .map(|(band, line)| (selection::Band::Above(band), line))
            .collect();

        self.top_rows = lines.len();
        let mut history = above.saturating_sub(self.top_rows);

        self.view.rows = history;
        self.lay();
        self.pin_scrolled_user(&mut lines, &mut history, width);

        let draft_top = above + strip_rows;
        self.editor_top = draft_top + usize::from(draft.lines.len() > 1);
        self.badge = draft.badge;

        // What the rows above and below the history say is kept as this screen
        // says it, so a drag that reaches them copies the text it crossed: a
        // fact, the border and a line of the draft are named rows like a
        // block's, and the rules and the fill between them are not.
        self.above = lines.clone();
        let cursor = draft.cursor;
        self.below = selection::Below::of(strip, draft.lines);
        self.below_top = above;

        let draft_top_u16 = u16::try_from(draft_top).unwrap_or(u16::MAX);
        let caret = cursor
            .filter(|_| self.focus() == Focus::Composer)
            .map(|(row, column)| (row.saturating_add(draft_top_u16), column));

        let marks = match self.pointer.drag {
            Some(drag) => crate::selection::marks(&self.frame(), drag.anchor, drag.head),
            None => Vec::new(),
        };
        let history_marks = marks
            .get(self.top_rows..self.top_rows + history)
            .unwrap_or_default();
        let marked = |at: usize, line: &Line| match marks.get(at).and_then(Option::as_ref) {
            Some(mark) => line.clone().selected(mark.start, mark.end),
            None => line.clone(),
        };
        let mut screen: Vec<Line> = lines
            .iter()
            .enumerate()
            .map(|(at, (_, line))| marked(at, line))
            .collect();
        screen.extend(paint::paint(&self.view.outline, history, history_marks));
        for (at, line) in self.below.lines().enumerate() {
            screen.push(marked(self.below_top + at, line));
        }
        screen.truncate(height);

        Screen {
            title,
            lines: screen,
            caret,
        }
    }

    /// The screen as a selection reads it: the rows it last drew above the
    /// history, the history, and the rows below it. A drag's ends and its copy
    /// both come from here, so the rows the person saw are the rows they took.
    fn frame(&self) -> selection::Frame<'_> {
        selection::Frame {
            above: &self.above,
            outline: &self.view.outline,
            history: self.view.rows,
            below: &self.below,
        }
    }

    /// Lays the history out in the rows it had on the last screen. A key
    /// that folds does this at once: the next key, which may come before
    /// any screen is shown, finds the cursor where the fold left it.
    fn lay(&mut self) {
        // The folds a person made were made at a zoom: at another, every
        // block is as that one shows it.
        if self.view.zoom != self.zoom {
            self.view.zoom = self.zoom;
            self.view.outline.unfold();
        }

        // What is arriving shows as far as this client has shown it, and a
        // block that has grown since the last frame is stamped anew for it.
        let shown = self.view.reveal.shown(self.now_ms);
        let arriving = self.view.reveal.due(self.now_ms);
        let blocks = page::blocks_at(&self.view.mirror, self.zoom, self.now_ms, &shown);
        // The block kinds and what they say are borrowed from the mirror
        // and the environment, so that the outline beneath is alone.
        let content = Lines::new(&self.view.mirror, &self.env)
            .at(self.now_ms)
            .showing(shown)
            .arriving(arriving);
        let width = usize::from(self.width);

        // A light whose words are whole keeps the cell it was held on: the
        // frame it lets go on is that block's own from then on.
        self.view
            .shine
            .let_go(&blocks, width, self.now_ms, &content);
        let content = content.phases(&self.view.shine);
        let banner = self.banner(width);

        self.view
            .outline
            .lay_with(banner, &blocks, &content, width, self.view.rows);
    }

    /// Pins the first line of the last scrolled-over user prompt at the top of
    /// the transcript when there is room, rolling back if shrinking reveals no
    /// scrolled prompt.
    fn pin_scrolled_user(
        &mut self,
        lines: &mut Vec<(selection::Band, Line)>,
        history: &mut usize,
        width: usize,
    ) {
        if *history < 2 || width == 0 {
            return;
        }
        let old_top = self.view.outline.top();
        let Some(initial) = (old_top > 0).then(|| self.scrolled_user_row()).flatten() else {
            return;
        };

        let saved_scroll = self.view.outline.scroll_state();
        self.view.rows = *history - 1;
        self.view.outline.set_height(self.view.rows);

        let resolved = if self.view.outline.top() == old_top {
            Some(initial)
        } else {
            self.scrolled_user_row()
        };

        if let Some((row_index, key)) = resolved
            && let Some(line) = self.view.outline.rows()[row_index].line()
        {
            let sticky_row = lines.len();
            let sticky_line = line.clone().clip(width).on(Some(Style::Paper));
            // The pinned prompt is a row of the history, and keeps its name:
            // no fact that arrives above it moves what a drag took.
            let band = selection::Band::Above(Above::Pinned(key));

            lines.push((band, sticky_line));
            self.sticky_prompt = Some((sticky_row, key));
            self.top_rows = lines.len();
            *history -= 1;
        } else {
            self.view.rows = *history;
            self.view.outline.set_height(self.view.rows);
            self.view.outline.restore_scroll(saved_scroll);
        }
    }

    /// The row index and key of the first non-blank line of the last live user
    /// prompt scrolled above the viewport, unless a live user prompt is already
    /// showing at row 0.
    fn scrolled_user_row(&self) -> Option<(usize, page::Key)> {
        let top = self.view.outline.top();
        if top == 0 {
            return None;
        }

        let nodes = self.view.mirror.history().nodes();
        let rows = self.view.outline.rows();
        let live_user = |row: &crate::outline::Row<page::Key, Line>| {
            if row.parent().is_some() {
                return None;
            }
            let key @ page::Key::Node(id) = row.key? else {
                return None;
            };

            is_live_user(nodes, id).then_some(key)
        };

        if rows
            .get(top)
            .filter(|row| matches!(row.part, OutlinePart::Head(_) | OutlinePart::Gap))
            .and_then(live_user)
            .is_some()
        {
            return None;
        }

        let (head_index, key) = rows[..top]
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, row)| {
                (row.part == OutlinePart::Head(0))
                    .then(|| live_user(row).map(|key| (index, key)))
                    .flatten()
            })?;

        rows[head_index..top]
            .iter()
            .enumerate()
            .take_while(|(_, row)| row.key == Some(key) && matches!(row.part, OutlinePart::Head(_)))
            .find_map(|(offset, row)| {
                let text = row.line()?.text();
                (!text.trim().is_empty()).then_some((head_index + offset, key))
            })
    }

    /// When the screen next changes with nothing happening, if it does: what
    /// the screen it was last asked for needs, laid out at that time.
    pub fn due(&self, now_ms: u64) -> Option<u64> {
        // What a menu covers is the transcript: neither the mark of work still
        // going, nor the front of the answer being shown out, nor a retry's
        // countdown on the border under it says anything while one is up.
        // Each is where the clock says it is when the menu goes away, so
        // nothing is lost by then — only the frames no person was offered are
        // spared.
        let shown = self.menus.is_empty().then(|| {
            let live = Live::new(&self.view.mirror, self.view.mirror.status_ms());
            // A lay from a past time names a turn that has already come: the
            // screen is owed a draw now, rather than a mark that never moves.
            let turning = match self.view.outline.turning() {
                Some(turn) if turn > now_ms => Some(turn),
                Some(_) => Some(now_ms),
                None => None,
            };

            [
                live.retry_due(now_ms),
                turning,
                self.view.reveal.due(now_ms),
            ]
        });

        shown
            .into_iter()
            .flatten()
            .flatten()
            .chain(self.notice_until)
            .chain(self.pending.until())
            .chain(self.again)
            .chain(self.view.mirror.seen_due())
            .chain(self.border_due(now_ms))
            .chain(self.pointer.due)
            .chain(self.draft_due())
            .min()
    }

    /// The time on the wall, as far as this client has counted it.
    fn wall_ms(&self) -> u64 {
        self.origin.started_unix_ms.saturating_add(self.now_ms)
    }

    /// Tells the person what happened; `handle` gives it the occurrence's
    /// deadline.
    fn tell(&mut self, text: String) {
        self.tell_as(notice::Severity::Info, text);
    }

    /// Tells the person what did not happen: it reads as a problem.
    fn tell_problem(&mut self, text: String) {
        self.tell_as(notice::Severity::Problem, text);
    }

    /// Says one thing in the status slot, and keeps it in the log. A
    /// notice is text on a row, so what a terminal would take as something
    /// else is escaped once, here.
    fn tell_as(&mut self, severity: notice::Severity, text: String) {
        let said = notice::Notice {
            text: lh_front::line::safe_borrowed(&text).into_owned(),
            severity,
            at_unix_ms: self.wall_ms(),
        };

        self.notices.push(said.clone());
        self.notice = Some(said);
        self.notice_until = None;
    }

    /// Drops a notice once its time is up, and a sequence whose next key
    /// waited too long: what was pressed reaches nothing, and says so — where
    /// no problem stands in the slot, which a half-key is not worth covering.
    fn expire(&mut self, now_ms: u64) {
        if self.notice_until.is_some_and(|until| now_ms >= until) {
            self.notice = None;
            self.notice_until = None;
        }

        if self.pending.due(now_ms) {
            let said = self.pending.said();

            self.pending.clear();

            if self.lost.is_none() {
                self.tell(format!("{said}: no command"));
                self.notice_until = Some(now_ms.saturating_add(notice::NOTICE_MS));
            }
        }
    }

    /// What the status slot says, and how it reads: a notice while it is
    /// live, a problem that is not resolved yet, and otherwise the keys of a
    /// sequence that waits for its next one. Nothing where none is.
    fn saying(&self) -> Option<(notice::Severity, Cow<'_, str>)> {
        match (&self.notice, &self.lost) {
            (Some(notice), _) => Some((notice.severity, Cow::Borrowed(notice.text.as_str()))),
            (None, Some(lost)) => Some((notice::Severity::Problem, Cow::Borrowed(lost.as_str()))),
            (None, None) if !self.pending.is_empty() => {
                let keys = self.pending.said();

                Some((notice::Severity::Info, Cow::Owned(format!("{keys} …"))))
            }
            (None, None) => None,
        }
    }

    /// Where the keys go now: to the menu while one is open, then to a
    /// question that waits and was not put off, then to the draft, which is
    /// where they always are otherwise.
    pub fn focus(&self) -> Focus {
        match (self.menus.is_empty(), self.asking()) {
            (false, _) => Focus::Menu,
            (true, Some(_)) => Focus::Question,
            (true, None) => Focus::Composer,
        }
    }

    /// Every unanswered approval in the shown session's subtree (itself and
    /// all descendants), in stable arrival order.
    fn queued(&self) -> Vec<Queued<'_>> {
        let shown = self.view.session.as_str();
        let own_live = self.view.mirror.head().is_some();
        let own_unanswered = self.view.mirror.unanswered();
        let mut own_included = false;
        let mut list = Vec::new();

        for entry in self.approvals.subtree(shown) {
            if entry.session == shown {
                let matches_own = if own_live {
                    match &self.view.mirror.question {
                        Some(question) => {
                            question.call == entry.asked.call.id
                                && own_unanswered == Some(question.call.as_str())
                        }
                        None => self
                            .view
                            .mirror
                            .status
                            .as_ref()
                            .is_some_and(|status| status.phase == Phase::Approval),
                    }
                } else {
                    true
                };
                if !matches_own {
                    continue;
                }
                own_included = true;
                list.push(Queued {
                    session: &entry.session,
                    call_id: &entry.asked.call.id,
                    call: Some(&entry.asked.call),
                    why: &entry.asked.why,
                    loads: &entry.asked.loads,
                    from: None,
                });
            } else {
                list.push(Queued {
                    session: &entry.session,
                    call_id: &entry.asked.call.id,
                    call: Some(&entry.asked.call),
                    why: &entry.asked.why,
                    loads: &entry.asked.loads,
                    from: relative_child(shown, &entry.session),
                });
            }
        }

        if !own_included
            && let Some(question) = &self.view.mirror.question
            && own_unanswered == Some(question.call.as_str())
            && !self.approvals.is_answered(shown, &question.call)
        {
            let call = self
                .view
                .mirror
                .history()
                .waiting(&question.call)
                .map(Called::call);
            list.push(Queued {
                session: shown,
                call_id: &question.call,
                call,
                why: &question.why,
                loads: &question.loads,
                from: None,
            });
        }

        list
    }

    /// Whether `call_id` of `session` was put off in the current view.
    fn is_deferred(&self, session: &str, call_id: &str) -> bool {
        self.view.deferred.get(session).map(String::as_str) == Some(call_id)
    }

    /// Unanswered approvals in the shown subtree that were not put off.
    fn active_queued(&self) -> Vec<Queued<'_>> {
        self.queued()
            .into_iter()
            .filter(|q| !self.is_deferred(q.session, q.call_id))
            .collect()
    }

    /// The `(session, call_id)` of the question that has the keys: one that
    /// waits, with no menu over it.
    fn asking(&self) -> Option<(&str, &str)> {
        if self.menus.is_empty() {
            self.waiting_target()
        } else {
            None
        }
    }

    /// The `(session, call_id)` of the head active approval in the shown
    /// subtree. A menu opened over it takes the keys, not the question, so
    /// what is read of it and the answer it takes are there again when the
    /// menu closes.
    fn waiting_target(&self) -> Option<(&str, &str)> {
        self.active_queued()
            .into_iter()
            .next()
            .map(|q| (q.session, q.call_id))
    }

    /// How many sessions beside the one shown are waiting on the person.
    fn waiting_count(&self) -> usize {
        let session = &self.view.session;

        self.briefs
            .values()
            .filter(|brief| {
                brief.id != *session
                    && brief.attention() < Attention::Running
                    && !self.surfaced_descendant_asking(brief)
            })
            .count()
    }

    /// Display model for the head active approval, with queue count.
    fn waiting_view(&self) -> Option<Waiting<'_>> {
        let active = self.active_queued();
        let total = active.len();
        let head = active.into_iter().next()?;

        Some(Waiting {
            call_id: head.call_id,
            call: head.call,
            why: head.why,
            loads: head.loads,
            from: head.from,
            total,
        })
    }

    /// Folds or unfolds `key` when it has a fold to give: a plain block has
    /// none. Lays out again so the next key, which may come before any
    /// screen is shown, finds the rows the fold left, and keeps the item's
    /// head in sight. Says whether it folded.
    fn fold(&mut self, key: page::Key) -> bool {
        let blocks = self.blocks();
        let Some(block) = blocks.iter().find(|block| block.key == key) else {
            return false;
        };
        if matches!(block.shape, Shape::Plain) {
            return false;
        }

        self.view.outline.toggle(key);
        self.lay();
        self.view.outline.show(key);
        true
    }

    /// Takes the draft back from the person's editor. An editor ends a
    /// file with a line break, which is no part of what was written.
    fn edited(&mut self, edited: Result<String, String>) {
        let set = edited.map(|text| {
            let text = text.trim_end_matches(['\n', '\r']);

            self.view.composer.replace(text.into())
        });

        match set {
            Ok(Err(_)) => self.tell_problem("too long for a draft: it is as it was".into()),
            Err(why) => self.tell_problem(format!("not edited: {why}")),
            Ok(Ok(())) => {}
        }
    }

    /// Says so when the last key did not fit the draft.
    fn full(&mut self) {
        if self.view.composer.refusal().is_some() {
            self.tell_problem("the draft is at its size limit".into());
        }
    }

    /// Answers the active question at the head of this subtree's queue.
    fn answer(&mut self, approval: Approval, note: Option<String>, intents: &mut Vec<Intent>) {
        let Some((session, call)) = self
            .waiting_target()
            .map(|(session, call)| (session.to_owned(), call.to_owned()))
        else {
            return;
        };

        self.answer_target(session, call, approval, note, intents);
    }

    /// Answers a specific waiting `(session, call)` and deduplicates further
    /// answers until the owner clears it.
    fn answer_target(
        &mut self,
        session: String,
        call: String,
        approval: Approval,
        note: Option<String>,
        intents: &mut Vec<Intent>,
    ) {
        intents.push(Intent::Send(Up::Answer {
            session: session.clone(),
            call: call.clone(),
            approval,
            note,
        }));
        self.approvals.mark_answered(&session, &call);
        self.view.deferred.remove(&session);

        if session == self.view.session {
            self.view.mirror.mark_answered(call);
        } else if let Some(view) = self.hidden.get_mut(&session) {
            view.mirror.mark_answered(call);
        }
    }

    /// Takes owner updates and asks the surface to announce new needs out of focus.
    fn down(&mut self, down: Down, now_ms: u64, intents: &mut Vec<Intent>) {
        match down {
            Down::Event { session, event } => {
                // The owner's word that it took this client's save: the tag
                // it went under is answered, on whatever path it came.
                if let Event::Draft { by, .. } = &event
                    && *by == self.client
                {
                    self.writing.remove(&session);
                }

                let shown = session == self.view.session;
                // What was on its way to a session no longer followed is
                // not taken: it is read anew when the session is shown.
                let written = &self.written;
                let client = self.client.as_str();
                let view = match self.hidden.get_mut(&session) {
                    _ if shown => &mut self.view,
                    Some(view) if view.followed() => view,
                    _ => return,
                };
                let effect = view.event_recalling(event, client, now_ms, &|text| {
                    recall::recalls(written, text)
                });
                let settled = view.mirror.pending().is_none();

                if settled {
                    self.tray.settle_prompt(&session);
                }
                if !effect.withdrawn_files.is_empty() {
                    self.tray.restore_media(&session, &effect.withdrawn_files);
                }
                if shown {
                    self.reheld();
                }

                match effect.told {
                    Some(told) if shown => self.tell(told),
                    Some(told) => self.tell(format!("{}: {told}", self.label(&session))),
                    None => {}
                }
            }

            Down::Page {
                tag,
                session,
                from,
                records,
            } => {
                let shown = session == self.view.session;
                let client = self.client.clone();
                let arrived = self
                    .views()
                    .find(|view| view.session == session)
                    .is_some_and(|view| view.page(tag, from, records, &client));

                if arrived && shown {
                    self.paged();
                    self.searched();
                }
            }

            Down::Created { tag, session } if self.creating == Some(tag) => {
                self.creating = None;
                self.show(&session);
            }

            // A save of a draft the owner did not take: what is typed is the
            // person's still, so it is said, and it is saved again.
            Down::Failed { tag, error }
                if self.writing.iter().any(|(_, written)| *written == tag) =>
            {
                let session = self
                    .writing
                    .iter()
                    .find(|(_, written)| **written == tag)
                    .map(|(session, _)| session.clone())
                    .expect("the save written under this tag");

                self.writing.remove(&session);
                let mut told = format!("draft not saved: {}", error.summary);
                for view in self.views().filter(|view| view.session == session) {
                    // A client tried as often as it tries says the draft is
                    // here alone rather than that one save did not take.
                    if let Some(still) = view.unsaved_again(now_ms) {
                        told = still;
                    }
                }

                if session == self.view.session {
                    self.tell_problem(told);
                } else {
                    self.tell_problem(format!("{}: {told}", self.label(&session)));
                }
            }

            Down::Failed { tag, error } if self.creating == Some(tag) => {
                self.creating = None;
                self.tell_problem(format!("no new session: {}", error.summary));
            }

            Down::Profiles { profiles, .. } => {
                self.profiles_known = true;
                let names = (profiles.iter()).map(|offer| offer.name.clone()).collect();
                self.profiles = profiles;
                self.offer(names)
            }

            Down::Uploaded { tag, session, file } => {
                self.uploaded(tag, &session, file);
            }

            Down::Loadable { tag, files } => {
                self.listed(tag, files, intents);
            }

            // A profile whose files cannot be listed has none to mention:
            // sending one says why.
            Down::Failed { tag, .. } if self.listed(tag, Vec::new(), intents) => {}

            Down::Recall { prompts, .. } => self.recalled(prompts),

            // The owner holds another draft than the one a save was written
            // from: nothing was replaced, and the two are joined here.
            Down::DraftConflict {
                session,
                text,
                caret,
                revision,
            } => {
                self.writing.remove(&session);
                let mut told = None;
                let mut unfit = None;

                for view in self.views().filter(|view| view.session == session) {
                    let (why, dropped) = view.conflicted(&text, caret, revision, now_ms);
                    told = told.or(why);
                    unfit = unfit.or(dropped);
                }

                if let Some(text) = unfit {
                    self.dropped(&session, text, intents);
                }
                if let Some(told) = told {
                    if session == self.view.session {
                        self.tell_problem(told);
                    } else {
                        self.tell_problem(format!("{}: {told}", self.label(&session)));
                    }
                }
            }

            Down::Context {
                tag,
                session,
                base_seq,
                slots,
            } => {
                if self
                    .fetching_context
                    .take_if(|asked| *asked == tag)
                    .is_some()
                {
                    if slots.is_empty() {
                        self.tell("there is no conversation to edit yet".into());
                    } else {
                        intents.push(Intent::EditContext {
                            session,
                            base_seq,
                            slots,
                        });
                    }
                }
            }

            Down::Gone { sessions } => self.departed(&sessions, false, intents),
            Down::Deleted { sessions } => self.departed(&sessions, true, intents),

            // Only the delete asked for last, answered under its own tag, is
            // known to be finished. Another client's delete is not this
            // client's to call done.
            Down::Done { tag } => {
                let mut settled_sessions = Vec::new();
                for view in self.views() {
                    if view.sent_done(tag) {
                        settled_sessions.push(view.session.clone());
                    }
                }
                for session in settled_sessions {
                    self.tray.settle_prompt(&session);
                }

                if let Some((_, label)) = self.deleting.take_if(|asked| asked.0 == tag) {
                    self.tell(format!("{label} deleted: its files are gone"));
                } else if let Some((_, summary)) =
                    self.applying_edit.take_if(|asked| asked.0 == tag)
                {
                    self.tell(format!("edited: {summary}"));
                } else {
                    let warmed = self
                        .views()
                        .find_map(|view| view.warmed(tag).then(|| view.session.clone()));

                    if let Some(session) = warmed {
                        if session == self.view.session {
                            self.tell("cache warmed".into());
                        } else {
                            self.tell(format!("{}: cache warmed", self.label(&session)));
                        }
                    }
                }
            }

            Down::Failed { tag, error } => {
                if self.upload_failed(tag, &error) {
                    return;
                }
                let mut claimed = None;
                let mut restored_files = None;
                for view in self.views() {
                    view.settle(tag);
                    if let Some((message, files)) = view.refused(tag, &error) {
                        if !files.is_empty() {
                            restored_files = Some((view.session.clone(), files));
                        }
                        claimed = Some((view.session.clone(), message));
                    }
                }
                if let Some((session, files)) = restored_files {
                    self.tray.restore_refused(&session, &files);
                }
                self.deleting.take_if(|asked| asked.0 == tag);
                self.fetching_context.take_if(|asked| *asked == tag);
                self.applying_edit.take_if(|asked| asked.0 == tag);

                let message = match claimed {
                    Some((session, message)) => {
                        if session == self.view.session {
                            message
                        } else {
                            format!("{}: {message}", self.label(&session))
                        }
                    }
                    None => crate::error_words(&error),
                };
                self.tell_problem(message);
            }

            Down::Asked { session, asked } => {
                for view in self.views() {
                    let keep = asked
                        .as_ref()
                        .is_some_and(|asked| view.deferred.get(&session) == Some(&asked.call.id));
                    if !keep {
                        view.deferred.remove(&session);
                    }
                }
                self.approvals.set(session, asked);
            }

            Down::Briefs { briefs } => {
                // A watch is answered with the whole list: what it leaves
                // out is gone, and nothing of it is added back here. What
                // comes without a watch is a change, and is merged.
                if std::mem::take(&mut self.watching) {
                    self.briefs.clear();
                    self.approvals.clear();
                    for view in self.views() {
                        let own_call = view.mirror.question.as_ref().map(|q| q.call.clone());
                        let own_session = view.session.clone();
                        view.deferred.retain(|session, call| {
                            *session == own_session && own_call.as_deref() == Some(call.as_str())
                        });
                    }
                }

                for brief in briefs {
                    let id = brief.id.clone();
                    let needs = matches!(
                        brief.attention(),
                        Attention::Asking | Attention::Failed | Attention::Unseen
                    );
                    let old = self.briefs.insert(id.clone(), brief);
                    let began = old.is_some_and(|old| {
                        matches!(old.attention(), Attention::Running | Attention::Idle)
                    });

                    if self.notify && !self.focused && began && needs {
                        let brief = &self.briefs[&id];
                        intents.push(Intent::Notify(format!(
                            "{}: {}",
                            self.label(&id),
                            roster::news(brief)
                        )));
                    }
                }
                self.relist();
            }

            _ => {}
        }
    }

    /// Continues a multi-page jump (`g g` or `[ [`) after an earlier page arrives.
    fn paged(&mut self) {
        let first = self.view.mirror.history().first();

        match self.view.fetch {
            view::Fetch::None | view::Fetch::Page => {}

            view::Fetch::First => {
                self.lay();
                self.view.outline.start();

                if first == 0 {
                    self.view.fetch = view::Fetch::None;
                }
            }

            view::Fetch::PrevPrompt => {
                self.lay();

                if self.prompt_in(Way::Back) || first == 0 {
                    self.view.fetch = view::Fetch::None;
                }
            }
        }
    }

    /// Every session held, the one on screen first.
    fn views(&mut self) -> impl Iterator<Item = &mut View> {
        std::iter::once(&mut self.view).chain(self.hidden.values_mut())
    }

    /// Asks the owner for what the mirrors lack.
    fn want(&mut self, intents: &mut Vec<Intent>) {
        if self.lost.is_some() {
            return;
        }
        self.rest(intents);

        let (mut tag, connections) = (self.tag, self.connections);
        for view in self.views() {
            view.want(&mut tag, connections, intents);
        }
        self.tag = tag;
        self.files(false, intents);
    }

    /// What a surface says of a question that waits on the person.
    fn waits(&self) -> Option<Line> {
        let count = self.queued().len();
        if count == 0 {
            return None;
        }

        let label = match count {
            1 => "approval waits".to_owned(),
            n => format!("{n} approvals wait"),
        };

        Some(Line::new(Style::Ask, &label).clip(usize::from(self.width)))
    }

    /// The first key that does `action` from `focus`, as a person reads it.
    pub(super) fn chord(&self, action: Action, focus: Focus) -> Option<String> {
        let command = COMMANDS.iter().find(|command| command.action == action)?;

        self.keymap.keys(command, focus).into_iter().next()
    }
}

/// Whether `id` is a live (non-rewound) user prompt node.
fn is_live_user(nodes: &[lh_session::history::Node], id: lh_session::history::Id) -> bool {
    if id.part != lh_session::history::Part::User {
        return false;
    }

    nodes.iter().rev().any(|node| match &node.kind {
        Kind::User(_) => node.id == id,
        Kind::Turn(_) => node
            .children
            .iter()
            .rev()
            .any(|child| child.id == id && matches!(child.kind, Kind::User(_))),
        _ => false,
    })
}

/// One unanswered approval in the currently shown session's subtree.
struct Queued<'a> {
    session: &'a str,
    call_id: &'a str,
    call: Option<&'a Call>,
    why: &'a str,
    loads: &'a [Load],
    from: Option<&'a str>,
}
