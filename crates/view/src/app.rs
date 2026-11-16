//! A person's sessions, and the one they work in.
//!
//! A surface hands in what happened and paints the screen that comes out.
//! It never decides what a key means, what is asked of the owner, or when a
//! question may be answered: a terminal and a page cannot differ in that.
mod along;
mod border;
mod connection;
mod copying;
mod keys;
mod menus;
mod mouse;
mod recall;
mod search;
mod sessions;
mod start;
mod view;

use crate::{
    command::{Action, COMMANDS, Focus},
    composer_paint,
    keys::{Fault, Keymap, Pending},
    outline::{Glyph, Shape},
    page::{
        Zoom,
        lines::{
            Env, Lines,
            live::{self, Fact, Live, Weight},
        },
    },
    paint, roster,
};
use lh_core::policy::Approval;
use lh_front::keys::{Key, MouseKind};
use lh_front::{Line, border::Part, line::Style};
use lh_session::{
    protocol::{Down, Up},
    record::Seq,
    roster::{Attention, Brief},
};
use std::collections::BTreeMap;
use view::View;

/// The most a count repeats a motion.
const REPEAT: u32 = 10_000;

/// How long transient feedback stays on the screen.
const NOTICE_MS: u64 = 6_000;

/// What happened, as a surface saw it.
pub enum Occurrence {
    Key(Key),
    /// Text put in at once: never a command, never a send.
    Paste(String),
    /// A primary press or wheel step on a surface cell.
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
    Found,
    /// The person's editor is closed: the draft as they left it there, or
    /// why there is none.
    Edited(Result<String, String>),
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
    /// Put the fully opened text of the selected block on the clipboard.
    Copy(String),
    /// Give the draft to the person's own editor. `Edited` answers.
    Edit(String),
    /// Show a text in the person's own editor. What they do to it there
    /// is not kept; `Edited` answers only when the editor failed.
    Read(String),
    /// Connect to the owner again as the same client. `Found` answers, or
    /// `Lost` with the reason.
    Connect,
    /// End the client. The session goes on.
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
    /// In a new session every call is allowed, and no rule is consulted.
    pub auto: bool,
    /// What the program calls itself, with its version: shown with its
    /// mark where a session has not begun. Empty, neither is.
    pub program: String,
    /// What the border of the draft says of the session at its right, in
    /// this order.
    pub border: Vec<Part>,
    /// The time, in milliseconds since 1970, at which the clock `handle`
    /// and `screen` are given read 0.
    pub started_unix_ms: u64,
}

pub struct App {
    /// The session on screen.
    view: View,
    /// How much of every session shows.
    zoom: Zoom,
    /// Those shown before, each as it was left, by id.
    hidden: BTreeMap<String, View>,
    /// The session shown before this one.
    before: Option<String>,
    /// The session on screen was put away: it is left for good.
    orphan: bool,
    /// How many times a session was left for another: the order in which
    /// those not on screen were left.
    leavings: u64,
    /// Every session the owner has, by id.
    briefs: BTreeMap<String, Brief>,
    origin: Origin,
    /// Who this client's prompts are from, as it said in its `Hello`.
    client: String,
    keymap: Keymap,
    pending: Pending,
    /// The menu surface, a stage on top of the one it was opened from. The
    /// last is the one shown, and it has the keys.
    menus: Vec<menus::Stage>,
    env: Env,
    width: u16,
    height: u16,
    /// The key of what was last sent to a session: the client's own, one
    /// count for all its sessions, and only growing.
    key: u64,
    tag: u64,
    /// When the last thing happened, on the clock `handle` is given.
    now_ms: u64,
    /// The session asked for under this tag, and not made yet.
    creating: Option<u64>,
    /// The person can see the surface.
    focused: bool,
    /// The draft border's row on the last screen.
    border: usize,
    /// The rows the session's start took at the top of the last screen.
    start_rows: usize,
    /// The left badge's visible display columns on the last screen.
    badge: usize,
    /// The end of a turn that is in sight, and since when.
    regarded: Option<(Seq, u64)>,
    /// One line the person should read: a refusal, what a key did.
    notice: Option<String>,
    /// When that line leaves.
    notice_until: Option<u64>,
    /// The notice on screen says that another Ctrl+C leaves, so the next
    /// one does: gone with that notice, whatever takes it away.
    quit_armed: bool,
    /// While there is no connection to the owner: what the person reads
    /// of it.
    lost: Option<String>,
    /// When to try for a connection again.
    again: Option<u64>,
    /// How many attempts in a row failed.
    tries: u32,
    /// The files a prompt can be sent with.
    along: along::Along,
    /// How the sessions beneath the one shown stood at the last layout.
    agents: String,
    /// The prompts written before in any session, the oldest first.
    written: Vec<String>,
    /// What a line was last searched for and gone to by.
    sought: String,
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
            hidden: BTreeMap::new(),
            before: None,
            orphan: false,
            leavings: 0,
            briefs: BTreeMap::new(),
            origin,
            client,
            keymap: Keymap::new()?,
            pending: Pending::default(),
            menus: Vec::new(),
            env,
            width,
            height,
            key: 0,
            tag: 0,
            now_ms: 0,
            creating: None,
            focused: true,
            border: 0,
            start_rows: 0,
            badge: 0,
            regarded: None,
            notice: None,
            notice_until: None,
            quit_armed: false,
            lost: None,
            again: None,
            tries: 0,
            along: along::Along::default(),
            agents: String::new(),
            written: Vec::new(),
            sought: String::new(),
        })
    }

    /// The session on screen.
    pub fn session(&self) -> &str {
        &self.view.session
    }

    /// What to ask of the owner first.
    pub fn open(&mut self) -> Vec<Intent> {
        let mut intents = vec![Intent::Send(Up::Watch), Intent::Send(Up::Recall)];

        self.want(&mut intents);
        intents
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
            Err(_) => self.tell("not sent: that is too long for a prompt".into()),
        }
        intents
    }

    /// Takes what happened at `now_ms`, on the clock `screen` is given.
    pub fn handle(&mut self, occurrence: Occurrence, now_ms: u64) -> Vec<Intent> {
        self.expire(now_ms);
        self.now_ms = now_ms;

        let mut intents = Vec::new();
        let asked = self.asking().map(str::to_owned);
        let shown = self.view.session.clone();

        match occurrence {
            Occurrence::Key(key) => self.key(key, &mut intents),

            Occurrence::Paste(text) => {
                self.notice = None;
                self.quit_armed = false;

                match (self.focus(), self.menus.last_mut()) {
                    (Focus::Question, _) => {}
                    (_, Some(stage)) => stage.menu.paste(&text),
                    _ => {
                        self.view.base = Focus::Composer;

                        if self.view.composer.paste(&text).is_err() {
                            self.tell("that would put the draft over its size limit".into());
                        }
                    }
                }
            }

            Occurrence::Mouse { kind, column, row } => {
                self.mouse(kind, column, row, &mut intents);
            }

            Occurrence::Resize { width, height } => {
                self.width = width;
                self.height = height;
            }

            Occurrence::Focused(focused) => self.focused = focused,

            Occurrence::Due => {}

            Occurrence::Down(down) => self.down(down, now_ms, &mut intents),

            Occurrence::Lost(why) => self.lose(why, now_ms),

            Occurrence::Found => self.find(&mut intents),

            Occurrence::Edited(edited) => self.edited(edited),
        }

        // New feedback gets this occurrence's clock, even if its words repeat.
        if self.notice.is_none() {
            self.notice_until = None;
        } else {
            self.notice_until
                .get_or_insert(now_ms.saturating_add(NOTICE_MS));
        }

        if self.again.is_some_and(|at| now_ms >= at) {
            self.again = None;
            intents.push(Intent::Connect);
        }

        // Another session is on screen: where the person looks is part
        // of how they work.
        if self.view.session != shown {
            intents.push(Intent::Send(Up::Did {
                session: self.view.session.clone(),
                what: "shown".into(),
            }));
        }

        // A question that has just taken the keys takes none of those
        // typed before it was shown.
        let asking = self.asking();
        if asking.is_some() && asking != asked.as_deref() {
            self.pending.clear();
            intents.push(Intent::DiscardInput);
        }

        self.regard(now_ms, &mut intents);
        self.want(&mut intents);
        intents
    }

    /// The screen at `now_ms`.
    pub fn screen(&mut self, now_ms: u64) -> Screen {
        self.expire(now_ms);
        self.now_ms = now_ms;

        let session = &self.view.session;
        let waiting = self
            .briefs
            .values()
            .filter(|brief| brief.id != *session && brief.attention() < Attention::Running)
            .count();
        let label = self.label(session);
        let mut title = match self.briefs.get(session) {
            Some(brief) => format!("{label} · {}", roster::state(brief)),
            None => label,
        };
        if waiting > 0 {
            title = format!("({waiting}) {title}");
        }

        if let Some(stage) = self.menus.last_mut() {
            // What the person should read stays in sight under a menu.
            let notice = self.notice.as_ref().or(self.lost.as_ref());
            let notice =
                notice.map(|notice| Line::new(Style::Notice, notice).clip(usize::from(self.width)));

            let rows = self.height - u16::from(notice.is_some() && self.height > 1);
            let (mut lines, caret) = stage.menu.screen(self.width, rows);

            lines.extend(notice);
            lines.truncate(usize::from(self.height));

            return Screen {
                title,
                lines,
                caret,
            };
        }

        let (width, height) = (usize::from(self.width), usize::from(self.height));

        // The draft takes what it needs, up to a third of the screen.
        let most = (self.height / 3).max(1);
        let laid = self.view.composer.lay(self.width, most);
        let rows = u16::try_from(laid.total_rows)
            .unwrap_or(most)
            .clamp(1, most);
        let (left, right) = self.badges(waiting);
        let draft = composer_paint::paint(&laid, self.width, rows, &left, &right);

        // What is always in sight, between the history and the draft.
        let mut facts = Live::new(&self.view.mirror, self.view.status_ms).facts(now_ms, width);
        if let Some(notice) = self.notice.as_ref().or(self.lost.as_ref()) {
            let lines = Line::new(Style::Notice, notice).wrap(width);

            facts.push(Fact::new(Weight::Told, lines));
        }

        // What must be read takes rows from the history, up to half the
        // screen. The rest keeps to a third.
        let above = height.saturating_sub(draft.lines.len());
        let facts = live::fit(facts, width, above.min(height / 2), height / 3);

        // The start of a session stands at the top of the screen, in what
        // the facts left of a third: branding gives way to what must be
        // read.
        let room = above.saturating_sub(facts.len()).min(height / 3);
        let start = self
            .start(width)
            .map(|fact| live::fit(vec![fact], width, room, room))
            .unwrap_or_default();

        let history = height.saturating_sub(start.len() + facts.len() + draft.lines.len());
        self.view.rows = history;
        self.lay();

        self.start_rows = start.len();
        self.border = start.len() + history + facts.len();
        self.badge = draft.badge;

        let above = u16::try_from(self.border).unwrap_or(u16::MAX);
        let caret = draft
            .cursor
            .filter(|_| self.focus() == Focus::Composer)
            .map(|(row, column)| (row.saturating_add(above), column));

        let mut lines = start;
        lines.extend(paint::paint(&self.view.outline, history));
        lines.extend(facts);
        lines.extend(draft.lines);
        lines.truncate(height);

        Screen {
            title,
            lines,
            caret,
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

        self.agents = self.beneath();

        let blocks = self.blocks();
        let content = Lines::new(&self.view.mirror, &self.env).beneath(&self.agents);
        let width = usize::from(self.width);

        self.view
            .outline
            .lay(&blocks, &content, width, self.view.rows);
    }

    /// When the screen next changes with nothing happening, if it does.
    pub fn due(&self, now_ms: u64) -> Option<u64> {
        Live::new(&self.view.mirror, self.view.status_ms)
            .due(now_ms)
            .into_iter()
            .chain(self.notice_until)
            .chain(self.again)
            .chain(self.regarded_at())
            .chain(self.border_due(now_ms))
            .min()
    }

    /// The time on the wall, as far as this client has counted it.
    fn wall_ms(&self) -> u64 {
        self.origin.started_unix_ms.saturating_add(self.now_ms)
    }

    /// Replaces feedback; `handle` gives it the occurrence's deadline.
    fn tell(&mut self, text: String) {
        self.notice = Some(text);
        self.notice_until = None;
        self.quit_armed = false;
    }

    /// Drops feedback once its time is up.
    fn expire(&mut self, now_ms: u64) {
        if self.notice_until.is_some_and(|until| now_ms >= until) {
            self.notice = None;
            self.notice_until = None;
            self.quit_armed = false;
        }
    }

    /// Where the keys go now: to the menu while one is open, then to a
    /// question that waits and was not put off, then where they were.
    pub fn focus(&self) -> Focus {
        match (self.menus.is_empty(), self.asking()) {
            (false, _) => Focus::Menu,
            (true, Some(_)) => Focus::Question,
            (true, None) => self.view.base,
        }
    }

    /// The call of the question that has the keys.
    fn asking(&self) -> Option<&str> {
        let call = self.view.question()?;
        let shown = self.menus.is_empty() && self.view.deferred.as_deref() != Some(call);

        shown.then_some(call)
    }

    /// Folds or unfolds what the cursor is on: always, or only when it
    /// shows `when`. Says whether it did.
    fn fold(&mut self, when: Option<Glyph>) -> bool {
        let Some(cursor) = self.view.outline.cursor() else {
            return false;
        };
        let blocks = self.blocks();
        let Some(block) = blocks.iter().find(|block| block.key == cursor) else {
            return false;
        };
        if when.is_some_and(|glyph| {
            matches!(block.shape, Shape::Plain)
                || self.view.outline.is_open(block) != (glyph == Glyph::Open)
        }) {
            return false;
        }

        self.view.outline.toggle(cursor);
        self.lay();
        true
    }

    /// Takes the draft back from the person's editor. An editor ends a
    /// file with a line break, which is no part of what was written.
    fn edited(&mut self, edited: Result<String, String>) {
        let set = edited.map(|text| {
            let text = text.trim_end_matches(['\n', '\r']);

            self.view.composer.set(text.into())
        });

        match set {
            Ok(Ok(())) => {}
            Ok(Err(_)) => self.tell("too long for a draft: it is as it was".into()),
            Err(why) => self.tell(format!("not edited: {why}")),
        }
    }

    /// Says so when the last key did not fit the draft.
    fn full(&mut self) {
        if self.view.composer.refusal().is_some() {
            self.tell("the draft is at its size limit".into());
        }
    }

    /// Answers the question that waits on this person. With a denial,
    /// `note` is what they tell the model instead.
    fn answer(&mut self, approval: Approval, note: Option<String>, intents: &mut Vec<Intent>) {
        let Some(call) = self.view.question().map(str::to_owned) else {
            return;
        };

        intents.push(Intent::Send(Up::Answer {
            session: self.view.session.clone(),
            call: call.clone(),
            approval,
            note,
        }));
        self.view.answered = Some(call);
    }

    /// Takes owner updates and asks the surface to announce new needs out of focus.
    fn down(&mut self, down: Down, now_ms: u64, intents: &mut Vec<Intent>) {
        match down {
            Down::Event { session, event } => {
                let shown = session == self.view.session;
                // What was on its way to a session no longer followed is
                // not taken: it is read anew when the session is shown.
                let view = match self.hidden.get_mut(&session) {
                    _ if shown => &mut self.view,
                    Some(view) if view.followed() => view,
                    _ => return,
                };
                let told = view.event(event, &self.client, now_ms);

                if shown {
                    self.reheld();
                }

                // Nothing more can be said to a question that is gone.
                if shown && self.view.mirror.question.is_none() {
                    self.menus
                        .retain(|stage| stage.text != Some(Action::Explain));
                }

                match told {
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

                if let Some(view) = self.views().find(|view| view.session == session) {
                    view.page(tag, from, records);
                }
                if shown {
                    self.searched();
                }
            }

            Down::Created { tag, session } if self.creating == Some(tag) => {
                self.creating = None;
                self.show(&session);
            }

            Down::Failed { tag, error } if self.creating == Some(tag) => {
                self.creating = None;
                self.tell(format!("no new session: {error}"));
            }

            Down::Profiles { profiles, .. } => self.offer(profiles),

            Down::Loadable { tag, files } => {
                self.listed(tag, files, intents);
            }

            // A profile whose files cannot be listed has none to mention:
            // sending one says why.
            Down::Failed { tag, .. } if self.listed(tag, Vec::new(), intents) => {}

            Down::Recall { prompts } => self.recalled(prompts),

            Down::Gone { sessions } => self.departed(&sessions, false, intents),
            Down::Deleted { sessions } => self.departed(&sessions, true, intents),

            Down::Failed { tag, error } => {
                for view in self.views() {
                    view.settle(tag);
                }
                self.tell(error);
            }

            Down::Briefs { briefs } => {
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

                    if !self.focused && began && needs {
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

        for view in std::iter::once(&mut self.view).chain(self.hidden.values_mut()) {
            view.want(&mut self.tag, intents);
        }
        self.files(false, intents);
    }

    /// The first key that does `action` from `focus`, as a person reads it.
    pub(super) fn chord(&self, action: Action, focus: Focus) -> Option<String> {
        let command = COMMANDS.iter().find(|command| command.action == action)?;

        self.keymap.keys(command, focus).into_iter().next()
    }
}
