//! One session as a person works in it.
//!
//! A surface hands in what happened and paints the screen that comes out.
//! It never decides what a key means, what is asked of the owner, or when a
//! question may be answered: a terminal and a page cannot differ in that.
use crate::{
    command::{Action, COMMANDS, Focus, Scroll, Way},
    composer::Composer,
    composer_paint,
    keys::{Fault, Keymap, Pending, Press},
    outline::{Glyph, Outline, Step},
    page::{
        self,
        lines::{Env, Lines, live::Live},
    },
    paint,
};
use lh_core::policy::Approval;
use lh_front::keys::{Code, Key};
use lh_front::{Line, line::Style};
use lh_session::{
    protocol::{Down, Event, Mirror, Up, Want},
    record::Outcome,
    roster::Brief,
};
use std::collections::BTreeMap;

/// Records read back at a time: the most the owner gives in one page.
const PAGE: usize = 4;

/// The most a count repeats a motion.
const REPEAT: u32 = 10_000;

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
    focus: Focus,
    /// Where the keys went before a question took them.
    before: Focus,
    /// The call whose question the person answered, until the owner takes
    /// the question away: it is not theirs to answer again.
    answered: Option<String>,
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
            focus: Focus::Composer,
            before: Focus::Composer,
            answered: None,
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
        let mut intents = Vec::new();

        match occurrence {
            // Nothing can be done here any more but leave.
            Occurrence::Key(_) | Occurrence::Paste(_) if self.lost => intents.push(Intent::Quit),

            Occurrence::Key(key) => self.key(key, &mut intents),

            Occurrence::Paste(text) => {
                self.notice = None;

                if self.focus == Focus::Question {
                    return intents;
                }
                self.focus = Focus::Composer;

                if self.composer.paste(&text).is_err() {
                    self.notice = Some("that would put the draft over its size limit".into());
                }
            }

            Occurrence::Resize { width, height } => {
                self.width = width;
                self.height = height;
            }

            Occurrence::Down(down) => self.down(down, now_ms, &mut intents),

            Occurrence::Lost => {
                self.lost = true;
                self.notice = Some(
                    "the connection to lh is gone: any key leaves, and `lh` attaches again".into(),
                );
            }
        }

        self.want(&mut intents);
        intents
    }

    /// The screen at `now_ms`.
    pub fn screen(&mut self, now_ms: u64) -> Screen {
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
            .filter(|_| self.focus == Focus::Composer)
            .map(|(row, column)| (row.saturating_add(above), column));

        let mut lines = paint::paint(&self.outline, history);
        lines.extend(facts);
        lines.extend(draft.lines);
        lines.truncate(height);

        Screen { lines, caret }
    }

    /// When the screen next changes with nothing happening, if it does.
    pub fn due(&self, now_ms: u64) -> Option<u64> {
        Live::new(&self.mirror, self.status_ms).due(now_ms)
    }

    /// Where the keys go now.
    pub fn focus(&self) -> Focus {
        self.focus
    }

    fn key(&mut self, key: Key, intents: &mut Vec<Intent>) {
        self.notice = None;

        match self.keymap.press(&mut self.pending, self.focus, key) {
            Press::Run { command, count } => {
                let moves = matches!(command.action, Action::Step(_) | Action::Scroll(_));
                let times = if moves {
                    count.unwrap_or(1).min(REPEAT)
                } else {
                    1
                };

                for _ in 0..times {
                    self.act(command.action, intents);
                }
            }

            Press::More => {}

            Press::Miss if self.focus == Focus::Composer => {
                self.composer.key(key);
                self.full();
            }

            Press::Miss => {}
        }
    }

    fn act(&mut self, action: Action, intents: &mut Vec<Intent>) {
        match action {
            Action::Send => {
                if self.composer.is_empty() {
                    return;
                }

                let text = self.composer.take();
                self.key += 1;
                self.sent = Some((self.key, text.clone()));
                self.outline.follow();

                intents.push(Intent::Send(Up::Prompt {
                    session: self.session.clone(),
                    key: self.key,
                    text,
                }));
            }

            Action::Newline => {
                self.composer.key(Key::new(Code::Enter));
                self.full();
            }

            Action::Stop => intents.push(Intent::Send(Up::Stop {
                session: self.session.clone(),
            })),

            Action::Quit => intents.push(Intent::Quit),

            Action::Focus(Focus::Question) if !self.asks() => {}
            Action::Focus(focus) => self.focus = focus,

            Action::Step(step) => {
                // Stepping back at the top asks for what is before it.
                self.further |= matches!(step, Step::Up | Step::First) && self.outline.top() == 0;

                self.outline.step(step);
                if step == Step::Last {
                    self.outline.follow();
                }
            }

            Action::Scroll(scroll) => {
                let (lines, way) = match scroll {
                    Scroll::Line(way) => (1, way),
                    Scroll::Half(way) => ((self.rows / 2).max(1), way),
                    Scroll::Page(way) => (self.rows.max(1), way),
                };
                let lines = isize::try_from(lines).unwrap_or(isize::MAX);

                match way {
                    Way::On => self.outline.scroll(lines),
                    Way::Back => {
                        self.further |= self.outline.top() == 0;
                        self.outline.scroll(-lines);
                    }
                }
            }

            Action::Toggle => {
                self.fold(None);
            }
            Action::Open => {
                self.fold(Some(Glyph::Closed));
            }
            Action::Close => {
                if !self.fold(Some(Glyph::Open)) {
                    self.outline.step(Step::Out);
                }
            }

            Action::Allow => self.answer(Approval::AllowOnce, intents),
            Action::Deny => self.answer(Approval::Deny, intents),
            Action::Later => self.focus = self.before,

            // This session is the first that needs the person: a question
            // put off is come back to as any other session's would be.
            Action::Waiting(_) if self.asks() => {
                self.before = self.focus;
                self.focus = Focus::Question;
            }

            _ => self.notice = Some("this client cannot do that yet".into()),
        }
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
            self.notice = Some("the draft is at its size limit".into());
        }
    }

    fn answer(&mut self, approval: Approval, intents: &mut Vec<Intent>) {
        if let Some(question) = &self.mirror.question {
            intents.push(Intent::Send(Up::Answer {
                session: self.session.clone(),
                call: question.call.clone(),
                approval,
                note: None,
            }));
            self.answered = Some(question.call.clone());
        }

        self.focus = self.before;
    }

    /// Whether a question waits on this person: one they have answered
    /// only waits on the owner.
    fn asks(&self) -> bool {
        let question = self.mirror.question.as_ref();

        question.is_some_and(|question| self.answered.as_ref() != Some(&question.call))
    }

    fn down(&mut self, down: Down, now_ms: u64, intents: &mut Vec<Intent>) {
        match down {
            Down::Event { session, event } if session == self.session => {
                self.event(event, now_ms, intents)
            }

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
                self.notice = Some(error);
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

    fn event(&mut self, event: Event, now_ms: u64, intents: &mut Vec<Intent>) {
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

        let asked = self
            .mirror
            .question
            .as_ref()
            .map(|question| question.call.clone());
        self.mirror.apply(event);
        let asks = self.mirror.question.as_ref().map(|question| &question.call);

        match asks {
            // A question the person has not seen: the keys go to it, and
            // none of those already typed.
            Some(call) if asked.as_ref() != Some(call) => {
                if self.focus != Focus::Question {
                    self.before = self.focus;
                }
                self.focus = Focus::Question;
                self.pending.clear();
                intents.push(Intent::DiscardInput);
            }

            None if self.focus == Focus::Question => self.focus = self.before,

            _ => {}
        }

        // A later call may bear the same name: only the question still
        // standing is the one answered.
        if self.mirror.question.is_none() {
            self.answered = None;
        }
    }

    /// The session did not take the prompt `key`: the person gets the text
    /// back unless they have begun another.
    fn refused(&mut self, key: u64, error: &str) {
        self.notice = Some(format!("not sent: {error}"));

        let Some((_, text)) = self.sent.take_if(|(sent, _)| *sent == key) else {
            return;
        };
        if self.composer.is_empty() {
            let _ = self.composer.set(text);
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

        let right = match self.focus {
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
            _ if self.asks() => {
                let keys = COMMANDS
                    .iter()
                    .find(|command| command.action == Action::Waiting(Way::On))
                    .map(|command| self.keymap.keys(command, self.focus))
                    .unwrap_or_default();

                match keys.first() {
                    Some(key) => Line::new(Style::Accent, &format!(" {key} answer ─")),
                    None => Line(Vec::new()),
                }
            }

            _ if glance.model.is_empty() => Line(Vec::new()),
            _ => Line::new(
                Style::Secondary,
                &format!(" {} · {} ─", glance.profile, glance.model),
            ),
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
