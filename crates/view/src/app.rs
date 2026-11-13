//! One session as a person works in it.
//!
//! A surface hands in what happened and paints the screen that comes out.
//! It never decides what a key means, what is asked of the owner, or when a
//! question may be answered: a terminal and a page cannot differ in that.
mod keys;
mod menus;

use crate::{
    command::{Action, COMMANDS, Focus, Way},
    composer::Composer,
    composer_paint,
    keys::{Fault, Keymap, Pending},
    outline::{Glyph, Outline},
    page::{
        self,
        lines::{Env, Lines, live::Live},
    },
    paint,
};
use lh_core::{model::Effort, policy::Approval};
use lh_front::keys::Key;
use lh_front::{Line, line::Style};
use lh_session::{
    protocol::{Down, Event, Mirror, Up, Want},
    record::{Outcome, Record},
    roster::Brief,
};
use std::collections::BTreeMap;

/// Records read back at a time: the most the owner gives in one page.
const PAGE: usize = 4;

/// The most a count repeats a motion.
const REPEAT: u32 = 10_000;

/// How long transient feedback stays on the screen.
const NOTICE_MS: u64 = 6_000;

/// What happened, as a surface saw it.
pub enum Occurrence {
    Key(Key),
    /// Text put in at once: never a command, never a send.
    Paste(String),
    Resize {
        width: u16,
        height: u16,
    },
    /// A message from the owner of the sessions.
    Down(Down),
    /// The connection to the owner is gone.
    Lost,
}

/// What the surface is to do.
#[derive(Debug, PartialEq)]
pub enum Intent {
    Send(Up),
    /// A question has just come up. Forget what was typed before it is
    /// shown: no key pressed earlier may answer it.
    DiscardInput,
    /// End the client. The session goes on.
    Quit,
}

/// What to show: one line a row, top to bottom, and where the caret is.
pub struct Screen {
    pub lines: Vec<Line>,
    /// Row and column, from 0.
    pub caret: Option<(u16, u16)>,
}

pub struct App {
    session: String,
    /// Who this client's prompts are from, as it said in its `Hello`.
    client: String,
    mirror: Mirror,
    outline: Outline<page::Key, Line>,
    composer: Composer,
    keymap: Keymap,
    pending: Pending,
    /// Where the keys go when no menu and no question takes them: the
    /// draft or the history.
    base: Focus,
    /// The menu surface, a stage on top of the one it was opened from. The
    /// last is the one shown, and it has the keys.
    menus: Vec<menus::Stage>,
    /// The call whose question the person put off.
    deferred: Option<String>,
    /// The call whose question the person answered, until the owner takes
    /// the question away: it is not theirs to answer again.
    answered: Option<String>,
    /// A rewind asked for under this key, and the prompt that comes back
    /// to the draft once the session has gone back.
    rewinding: Option<(u64, String)>,
    env: Env,
    width: u16,
    height: u16,
    /// The rows the history had on the last screen: what a page of
    /// scrolling is.
    rows: usize,
    /// The key of the last prompt: the client's own, and only growing.
    key: u64,
    tag: u64,
    /// A subscription was asked for and has not begun.
    subscribing: bool,
    /// The page asked for and not answered yet.
    reading: Option<u64>,
    /// The person wants to see further back than the window goes.
    further: bool,
    /// The last prompt sent, to give back if the session refuses it.
    sent: Option<(u64, String)>,
    /// When the status last changed, on the clock `screen` is given.
    status_ms: u64,
    /// The sessions beneath this one, by id.
    children: BTreeMap<String, Brief>,
    /// One line the person should read: a refusal, a lost connection.
    notice: Option<String>,
    /// When transient feedback leaves; a lost connection has no deadline.
    notice_until: Option<u64>,
    /// The notice on screen says that another Ctrl+C leaves, so the next
    /// one does: gone with that notice, whatever takes it away.
    quit_armed: bool,
    lost: bool,
}

impl App {
    /// A view of `session` for a client that said it is `client`.
    pub fn new(
        session: String,
        client: String,
        env: Env,
        width: u16,
        height: u16,
    ) -> Result<Self, Fault> {
        Ok(Self {
            session,
            client,
            mirror: Mirror::new(PAGE),
            outline: Outline::default(),
            composer: Composer::new(),
            keymap: Keymap::new()?,
            pending: Pending::default(),
            base: Focus::Composer,
            menus: Vec::new(),
            deferred: None,
            answered: None,
            rewinding: None,
            env,
            width,
            height,
            rows: 0,
            key: 0,
            tag: 0,
            subscribing: false,
            reading: None,
            further: false,
            sent: None,
            status_ms: 0,
            children: BTreeMap::new(),
            notice: None,
            notice_until: None,
            quit_armed: false,
            lost: false,
        })
    }

    /// What to ask of the owner first.
    pub fn open(&mut self) -> Vec<Intent> {
        let mut intents = vec![Intent::Send(Up::Watch)];

        self.want(&mut intents);
        intents
    }

    /// Takes what happened at `now_ms`, on the clock `screen` is given.
    pub fn handle(&mut self, occurrence: Occurrence, now_ms: u64) -> Vec<Intent> {
        self.expire(now_ms);

        let mut intents = Vec::new();
        let asked = self.asking().map(str::to_owned);

        match occurrence {
            // Nothing can be done here any more but leave.
            Occurrence::Key(_) | Occurrence::Paste(_) if self.lost => intents.push(Intent::Quit),

            Occurrence::Key(key) => self.key(key, &mut intents),

            Occurrence::Paste(text) => {
                self.notice = None;
                self.quit_armed = false;

                match (self.focus(), self.menus.last_mut()) {
                    (Focus::Question, _) => {}
                    (_, Some(stage)) => stage.menu.paste(&text),
                    _ => {
                        self.base = Focus::Composer;

                        if self.composer.paste(&text).is_err() {
                            self.tell("that would put the draft over its size limit".into());
                        }
                    }
                }
            }

            Occurrence::Resize { width, height } => {
                self.width = width;
                self.height = height;
            }

            Occurrence::Down(down) => self.down(down, now_ms),

            Occurrence::Lost => {
                self.lost = true;
                self.tell(
                    "the connection to lh is gone: any key leaves, and `lh` attaches again".into(),
                );
            }
        }

        // New feedback gets this occurrence's clock, even if its words repeat.
        if self.notice.is_none() {
            self.notice_until = None;
        } else if !self.lost {
            self.notice_until
                .get_or_insert(now_ms.saturating_add(NOTICE_MS));
        }

        // A question that has just taken the keys takes none of those
        // typed before it was shown.
        let asking = self.asking();
        if asking.is_some() && asking != asked.as_deref() {
            self.pending.clear();
            intents.push(Intent::DiscardInput);
        }

        self.want(&mut intents);
        intents
    }

    /// The screen at `now_ms`.
    pub fn screen(&mut self, now_ms: u64) -> Screen {
        self.expire(now_ms);

        if let Some(stage) = self.menus.last_mut() {
            let (lines, caret) = stage.menu.screen(self.width, self.height);

            return Screen { lines, caret };
        }

        let (width, height) = (usize::from(self.width), usize::from(self.height));

        // The draft takes what it needs, up to a third of the screen.
        let most = (self.height / 3).max(1);
        let laid = self.composer.lay(self.width, most);
        let rows = u16::try_from(laid.total_rows)
            .unwrap_or(most)
            .clamp(1, most);
        let (left, right) = self.badges();
        let draft = composer_paint::paint(&laid, self.width, rows, &left, &right);

        // What is always in sight, between the history and the draft.
        let mut facts = Live::new(&self.mirror, self.status_ms).lines(now_ms, width);
        facts.extend(self.standing(width));
        if let Some(notice) = &self.notice {
            facts.push(Line::new(Style::Accent, notice).clip(width));
        }
        facts.truncate(height / 3);

        let history = height.saturating_sub(facts.len() + draft.lines.len());
        let blocks = page::blocks(&self.mirror);
        let content = Lines::new(&self.mirror, &self.env);
        self.outline.lay(&blocks, &content, width, history);
        self.rows = history;

        let above = u16::try_from(history + facts.len()).unwrap_or(u16::MAX);
        let caret = draft
            .cursor
            .filter(|_| self.focus() == Focus::Composer)
            .map(|(row, column)| (row.saturating_add(above), column));

        let mut lines = paint::paint(&self.outline, history);
        lines.extend(facts);
        lines.extend(draft.lines);
        lines.truncate(height);

        Screen { lines, caret }
    }

    /// When the screen next changes with nothing happening, if it does.
    pub fn due(&self, now_ms: u64) -> Option<u64> {
        Live::new(&self.mirror, self.status_ms)
            .due(now_ms)
            .into_iter()
            .chain(self.notice_until)
            .min()
    }

    /// Replaces feedback; `handle` gives it the occurrence's deadline.
    fn tell(&mut self, text: String) {
        self.notice = Some(text);
        self.notice_until = None;
        self.quit_armed = false;
    }

    /// Drops feedback once its time is up, never a lost-connection notice.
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
            (true, None) => self.base,
        }
    }

    /// The call of the question that has the keys.
    fn asking(&self) -> Option<&str> {
        let call = self.question()?;
        let shown = self.menus.is_empty() && self.deferred.as_deref() != Some(call);

        shown.then_some(call)
    }

    /// Folds or unfolds what the cursor is on: always, or only when it
    /// shows `when`. Says whether it did.
    fn fold(&mut self, when: Option<Glyph>) -> bool {
        let Some(cursor) = self.outline.cursor() else {
            return false;
        };
        let shows = |glyph: Glyph| {
            let rows = self.outline.rows().iter();
            rows.filter(|row| row.key == cursor)
                .any(|row| row.glyph == glyph)
        };

        if when.is_some_and(|glyph| !shows(glyph)) {
            return false;
        }

        self.outline.toggle(cursor);
        true
    }

    /// Says so when the last key did not fit the draft.
    fn full(&mut self) {
        if self.composer.refusal().is_some() {
            self.tell("the draft is at its size limit".into());
        }
    }

    /// Answers the question that waits on this person. With a denial,
    /// `note` is what they tell the model instead.
    fn answer(&mut self, approval: Approval, note: Option<String>, intents: &mut Vec<Intent>) {
        let Some(call) = self.question().map(str::to_owned) else {
            return;
        };

        intents.push(Intent::Send(Up::Answer {
            session: self.session.clone(),
            call: call.clone(),
            approval,
            note,
        }));
        self.answered = Some(call);
    }

    /// The call of the question that waits on this person: one they have
    /// answered only waits on the owner.
    fn question(&self) -> Option<&str> {
        let call = self.mirror.question.as_ref()?.call.as_str();

        (self.answered.as_deref() != Some(call)).then_some(call)
    }

    fn down(&mut self, down: Down, now_ms: u64) {
        match down {
            Down::Event { session, event } if session == self.session => self.event(event, now_ms),

            Down::Page {
                tag,
                session,
                from,
                records,
            } if session == self.session && self.reading == Some(tag) => {
                self.reading = None;
                self.further = false;
                self.mirror.page(from, records);
            }

            Down::Failed { tag, error } => {
                if self.reading == Some(tag) {
                    self.reading = None;
                    self.further = false;
                }
                self.tell(error);
            }

            Down::Briefs { briefs } => {
                let beneath = format!("{}/", self.session);

                for brief in briefs {
                    if brief.id.starts_with(&beneath) {
                        self.children.insert(brief.id.clone(), brief);
                    }
                }
            }

            _ => {}
        }
    }

    fn event(&mut self, event: Event, now_ms: u64) {
        if let Event::Refused { client, key, error } = &event
            && *client == self.client
        {
            self.refused(*key, error);
        }

        if matches!(event, Event::Head { .. }) {
            self.subscribing = false;
        }
        if matches!(event, Event::Head { .. } | Event::Status(_)) {
            self.status_ms = now_ms;
        }

        // The session went back: the prompt that stood there is the
        // person's to send again, unless they have begun another.
        let rewound = matches!(&event, Event::Record { record, .. }
            if matches!(**record, Record::Rewind { .. }));
        if rewound && let Some((_, draft)) = self.rewinding.take() {
            self.restore(draft);
        }

        self.mirror.apply(event);

        // A later call may bear the same name: only the question still
        // standing is the one answered or put off, and nothing more can be
        // said to one that is gone.
        if self.mirror.question.is_none() {
            self.answered = None;
            self.deferred = None;
            self.menus
                .retain(|stage| stage.text != Some(Action::Explain));
        }
    }

    /// The session did not take what was sent under `key`. A prompt comes
    /// back to the person.
    fn refused(&mut self, key: u64, error: &str) {
        self.rewinding.take_if(|(asked, _)| *asked == key);

        match self.sent.take_if(|(sent, _)| *sent == key) {
            Some((_, text)) => {
                self.tell(format!("not sent: {error}"));
                self.restore(text);
            }
            None => self.tell(format!("not done: {error}")),
        }
    }

    /// Gives a prompt back to the draft, unless another was begun.
    fn restore(&mut self, text: String) {
        if self.composer.is_empty() && self.composer.set(text).is_ok() {
            self.base = Focus::Composer;
        }
    }

    /// Asks the owner for what the mirror lacks, one request at a time.
    fn want(&mut self, intents: &mut Vec<Intent>) {
        if self.lost {
            return;
        }

        match self.mirror.want(self.further) {
            Some(Want::Subscribe) if !self.subscribing => {
                self.subscribing = true;
                intents.push(Intent::Send(Up::Subscribe {
                    session: self.session.clone(),
                }));
            }

            Some(Want::Read { from, limit }) if self.reading.is_none() => {
                self.tag += 1;
                self.reading = Some(self.tag);
                intents.push(Intent::Send(Up::Read {
                    tag: self.tag,
                    session: self.session.clone(),
                    from,
                    limit,
                }));
            }

            _ => {}
        }
    }

    /// What stands on the draft's border: the session at the left; at the
    /// right its model, or the keys that answer a question.
    fn badges(&self) -> (Line, Line) {
        let glance = &self.mirror.glance;
        let name = glance.name.as_deref().unwrap_or(&self.session);
        let left = Line::new(Style::Secondary, &format!("─ {name} "));

        let right = match self.focus() {
            Focus::Question => {
                let answers = [
                    (Action::Allow, "allow"),
                    (Action::Deny, "deny"),
                    (Action::Later, "later"),
                ];
                let keys: Vec<String> = answers
                    .iter()
                    .filter_map(|(action, word)| {
                        let command = COMMANDS.iter().find(|command| command.action == *action)?;
                        let keys = self.keymap.keys(command, Focus::Question);

                        Some(format!("{} {word}", keys.first()?))
                    })
                    .collect();

                Line::new(Style::Accent, &format!(" {} ─", keys.join(" · ")))
            }

            // A question put off: how to come back to it.
            _ if self.question().is_some() => {
                let keys = COMMANDS
                    .iter()
                    .find(|command| command.action == Action::Waiting(Way::On))
                    .map(|command| self.keymap.keys(command, self.base))
                    .unwrap_or_default();

                match keys.first() {
                    Some(key) => Line::new(Style::Accent, &format!(" {key} answer ─")),
                    None => Line(Vec::new()),
                }
            }

            _ if glance.model.is_empty() => Line(Vec::new()),
            _ => {
                // The effort, when the person or the profile chose one.
                let effort = glance.effort.filter(|effort| *effort != Effort::Default);
                let effort = effort.map(|effort| format!(" · {}", effort.label()));
                let effort = effort.unwrap_or_default();

                Line::new(
                    Style::Secondary,
                    &format!(" {} · {}{effort} ─", glance.profile, glance.model),
                )
            }
        };

        (left, right)
    }

    /// How the sessions beneath this one stand, in one line.
    fn standing(&self, width: usize) -> Option<Line> {
        let beneath = self.session.len() + 1;

        let each: Vec<String> = (self.children.values())
            .map(|brief| {
                let state = match (&brief.fault, brief.phase, &brief.ended) {
                    (Some(_), _, _) => "failed",
                    (None, Some(phase), _) => phase.label(),
                    (None, None, Some(ended)) => match ended.outcome {
                        Outcome::Completed => "done",
                        Outcome::ApprovalRequired => "needs approval",
                        Outcome::Cancelled => "stopped",
                        Outcome::Failed => "failed",
                    },
                    (None, None, None) => "idle",
                };

                format!("{} {state}", &brief.id[beneath..])
            })
            .collect();

        if each.is_empty() {
            return None;
        }

        Some(Line::new(Style::Secondary, &format!("agents: {}", each.join(" · "))).clip(width))
    }
}
