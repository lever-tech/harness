//! The window's state: what the coordinator last said, what the person is
//! writing, and the link both go over.
//!
//! Nothing of a session is worked out here. Lines of the owner's go into the
//! shared coordinator whole, what a person does goes in as an [`Action`], and
//! what comes back is drawn as it is.
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{Receiver, channel},
    },
    time::Duration,
};

use lh_client::protocol::UPLOAD_LIMIT;
use lh_web::{
    action::{Action, ReviewWay, Rings},
    coordinator::Coordinator,
    state::{Answer, BlockOut, FileOut, NoticeOut, RingOut, Row, State},
};
use rune::{FileHandle, ImageCache, TextEdit, Tx, Waker};
use rune_kit::shell::PaneState;

use crate::{
    config::{Config, Theme},
    drafts::{self, Drafts, NEW},
    link::{Down, Launch, Link, Upload},
    palette::{Palette, title},
    platform::{self, client, offset, wall},
    usage::Usage,
    view::COMPOSER,
};

/// The longest wait between two tries to reach the owner.
const AGAIN_MOST: u64 = 30_000;

/// Lines read in one look, so that a flood of them never holds a frame.
const LINES_MOST: usize = 64;

/// The frames a fold is given to settle before the end is followed again.
const SETTLING: u8 = 3;

/// The kinds whose line opens onto what they hold.
const FOLDING: [&str; 7] = [
    "call", "agent", "thought", "failed", "work", "group", "footer",
];

/// A prompt written before there was a session for it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Opening {
    /// The session is asked for.
    Making,
    /// It is there, and its files are still to go.
    Made(String),
    /// Everything but the prompt went.
    Sending(String),
}

/// Where a file that goes with the next prompt is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Held(usize),
    Sent(u64),
}

pub struct App {
    pub theme: Theme,
    launch: Launch,
    pub rings: Rings,
    wake: Option<Waker>,
    link: Option<Link>,
    core: Coordinator,
    client: String,
    /// The window's own clock, in milliseconds.
    pub now: u64,

    /// The last answer's state. What an answer leaves out as unchanged is
    /// kept beside it.
    pub state: State,
    pub sessions: Vec<Row>,
    pub blocks: Vec<BlockOut>,
    pub loadable: Vec<FileOut>,
    pub notices: Vec<NoticeOut>,

    /// When the owner is tried again, and how many tries failed.
    again: Option<u64>,
    fails: u32,
    /// Why there is no link.
    pub gone: String,

    pub edit: TextEdit,
    pub drafts: Drafts,
    /// Files for a session that is not made yet.
    pub held: Vec<FileHandle>,
    opening: Option<Opening>,

    pub palette: Option<Palette>,
    /// What was spent, where the person looks at it.
    pub usage: Option<Usage>,
    /// The images of the conversation, where there is a server to have them of.
    pub images: Option<ImageCache>,
    pub pane: PaneState,
    /// What the person opened or closed themselves, by block.
    folds: HashMap<String, bool>,

    /// The end of the conversation is in view.
    pub at_bottom: bool,
    /// What is added at the end keeps the end in view.
    pub following: bool,
    settling: u8,

    /// The window has the keyboard, as the last view of it was told.
    pub focused: Cell<bool>,
    /// What was last said to be in sight.
    sighted: Option<(Option<String>, Option<String>, bool)>,
    look: bool,
    /// One line of this window's own, and when it goes.
    said: Option<(String, u64)>,
    /// When the notice that stands goes: its number and the moment.
    stands: Option<(u64, u64)>,
    /// When the provider is asked again.
    pub retry_at: Option<u64>,
    /// The rings of this answer, for the caller to post.
    rung: Vec<RingOut>,
    clicks: Option<Receiver<String>>,
    /// The keyboard was given to the field, as a window opens on it.
    begun: bool,

    /// There is room for one pane, as the last view of the window was told.
    pub narrow: Cell<bool>,
    /// The sessions stand where the conversation does, in a narrow window.
    pub roster: bool,
    /// The session an address names, until the list that has it came.
    wanted: Option<String>,
    /// The address says what is on screen.
    addressed: Option<String>,
}

impl App {
    pub fn new(config: &Config, trouble: Option<String>) -> Self {
        let mut core = Coordinator::new();
        // An answer to nothing: the state a window opens on.
        let state = core.apply(Action::Lost).state;
        let kept = platform::kept_new();
        let mut drafts = Drafts::default();
        drafts.write(NEW, &kept, kept.len(), 0);

        Self {
            theme: config.theme,
            launch: config.launch(),
            rings: config.notify,
            wake: None,
            link: None,
            core,
            client: client(),
            now: 0,
            state,
            sessions: Vec::new(),
            blocks: Vec::new(),
            loadable: Vec::new(),
            notices: Vec::new(),
            again: Some(0),
            fails: 0,
            gone: String::new(),
            edit: TextEdit::new(kept),
            drafts,
            held: Vec::new(),
            opening: None,
            palette: None,
            usage: None,
            images: None,
            pane: PaneState::new(276.0).range(180.0, 480.0),
            folds: HashMap::new(),
            at_bottom: true,
            following: true,
            settling: 0,
            focused: Cell::new(true),
            sighted: None,
            look: false,
            said: trouble.map(|text| (text, u64::MAX)),
            stands: None,
            retry_at: None,
            rung: Vec::new(),
            clicks: None,
            begun: false,
            narrow: Cell::new(false),
            roster: false,
            wanted: None,
            addressed: None,
        }
    }

    pub fn start(&mut self, wake: Waker) {
        let (tell, clicks) = channel();
        let (tell, woken) = (Mutex::new(tell), wake.clone());
        let tell = Arc::new(move |session: String| {
            let _ = tell
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .send(session);
            woken();
        });
        platform::on_ring({
            let tell = tell.clone();
            move |session| tell(session)
        });

        rune_notify::on_click(move |click| {
            rune_notify::bring_to_front();
            tell(click.get("session").unwrap_or_default().to_owned());
        });
        self.clicks = Some(clicks);
        self.images = Some(ImageCache::new(wake.clone()));
        self.wake = Some(wake);
    }

    /// The window was told whether it has the keyboard. A look follows, which
    /// is what says a session was seen.
    pub fn focus(&self, focused: bool) {
        if self.focused.replace(focused) != focused
            && let Some(wake) = &self.wake
        {
            wake();
        }
    }

    // ---- the turn of the window ----

    /// Everything that happens without the person. `true` where something of
    /// the window changed.
    pub fn poll(&mut self, clock: f64, tx: &mut Tx) -> bool {
        self.now = (clock.max(0.0) * 1000.0) as u64;

        if !std::mem::replace(&mut self.begun, true) {
            self.compose(tx);
        }

        let mut changed = self.reach();
        changed |= self.read(tx);
        changed |= self.clicked();
        changed |= self.usage.as_mut().is_some_and(Usage::read);
        changed |= self.arrive();
        changed |= self.settle();
        self.advance();
        self.save();
        changed |= self.sight();
        changed |= self.expire();
        self.address(tx);

        for ring in std::mem::take(&mut self.rung) {
            platform::post(&ring);
        }
        if let Some(due) = self.due() {
            let wait = due.saturating_sub(self.now).clamp(1, 60_000);
            tx.wake_after(Duration::from_millis(wait));
        }

        changed
    }

    /// The next moment something is to be done that nothing else wakes for.
    fn due(&self) -> Option<u64> {
        let second = |until: u64| match (until.saturating_sub(self.now)) % 1000 {
            _ if until <= self.now => self.now + 1000,
            0 => self.now + 1000,
            part => self.now + part,
        };

        [
            self.again,
            self.drafts.due(),
            self.state.due,
            self.state.seen_due,
            self.stands.map(|(_, at)| at),
            self.said.as_ref().map(|(_, at)| *at),
            self.retry_at.map(second),
            (self.settling > 0).then_some(self.now),
        ]
        .into_iter()
        .flatten()
        .filter(|at| *at != u64::MAX)
        .min()
    }

    /// Opens the link where there is none and it is time to.
    fn reach(&mut self) -> bool {
        if self.link.is_some() || self.again.is_none_or(|at| at > self.now) {
            return false;
        }
        let Some(wake) = self.wake.clone() else {
            return false;
        };
        self.again = None;

        match Link::open(&self.launch, Arc::new(move || wake())) {
            Ok(link) => {
                self.link = Some(link);
                self.act(Action::Connect {
                    client: self.client.clone(),
                    utc_offset_seconds: offset(),
                    wall_ms: Some(wall()),
                });
                self.drafts.hurry(true);
            }
            Err(why) => self.lose(why),
        }
        true
    }

    fn lose(&mut self, why: String) {
        self.link = None;
        self.act(Action::Lost);
        self.gone = why;

        // Another version is not one to ask again: nothing here can change it.
        if self.state.connection != "incompatible" {
            let wait = (1000 << self.fails.min(5)).min(AGAIN_MOST);
            self.again = Some(self.now + wait);
            self.fails += 1;
        }
    }

    pub fn try_again(&mut self) {
        if self.link.is_none() {
            self.fails = 0;
            self.again = Some(0);
        }
    }

    fn read(&mut self, tx: &mut Tx) -> bool {
        for count in 0..LINES_MOST {
            let Some(down) = self.link.as_ref().and_then(Link::next) else {
                return count > 0;
            };

            match down {
                Down::Line(line) => self.line(&line),
                Down::Unsent { tag, why } => {
                    self.act(Action::CancelUpload { tag });
                    self.say(format!("a file was not sent: {why}"));
                }
                Down::Gone(why) => self.lose(why),
            }
        }

        tx.request_poll();
        true
    }

    /// The window is shown again, or put away. What was lost while nobody
    /// looked is found now.
    pub fn shown(&mut self, shows: bool, _: &mut Tx) {
        if !shows {
            return;
        }
        match &self.link {
            Some(link) => link.check(),
            None => self.try_again(),
        }
    }

    // ---- the address, where a page has one ----

    /// The address names a session, or none.
    #[cfg_attr(
        not(target_arch = "wasm32"),
        expect(dead_code, reason = "a window has no address")
    )]
    pub fn go(&mut self, url: &str, _: &mut Tx) {
        let named = named(url);

        self.addressed.clone_from(&named);
        match named {
            Some(session) => self.wanted = Some(session),
            None => {
                self.wanted = None;
                if self.state.selected.is_some() {
                    self.select(None);
                }
            }
        }
    }

    /// Opens the session the address asked for, once there is a list to find
    /// it in.
    fn arrive(&mut self) -> bool {
        if self.state.connection != "online" || self.sessions.is_empty() {
            return false;
        }
        let Some(session) = self.wanted.take() else {
            return false;
        };
        self.select(Some(session));
        true
    }

    /// Has the address say what is on screen, so that Back leads to what was.
    fn address(&mut self, tx: &mut Tx) {
        if self.wanted.is_some() || self.addressed == self.state.selected {
            return;
        }
        self.addressed.clone_from(&self.state.selected);

        let to = match &self.addressed {
            Some(session) => format!("#{session}"),
            // A page's own directory: an empty fragment would stay in sight.
            None => "./".into(),
        };
        let _ = tx.push_url(&to);
    }

    /// One line of the owner's.
    pub fn line(&mut self, line: &[u8]) {
        let answer = self.core.take(line);
        self.take(answer);
        self.look = true;
    }

    fn clicked(&mut self) -> bool {
        let Some(session) = self
            .clicks
            .as_ref()
            .and_then(|clicks| clicks.try_recv().ok())
        else {
            return false;
        };
        if !session.is_empty() {
            self.select(Some(session));
        }
        true
    }

    /// Follows the end again once a fold has taken its place, where the end is
    /// still what shows.
    fn settle(&mut self) -> bool {
        if self.settling == 0 {
            return false;
        }
        self.settling -= 1;

        if self.settling == 0 && self.at_bottom {
            self.following = true;
        }
        true
    }

    /// Says what is in sight, where that changed or its time came.
    fn sight(&mut self) -> bool {
        let away = !self.focused.get();
        let seen = (self.at_bottom && !away)
            .then(|| self.state.seen_seq.clone())
            .flatten();
        let sighted = Some((self.state.selected.clone(), seen.clone(), away));
        let due = [self.state.due, self.state.seen_due]
            .into_iter()
            .flatten()
            .any(|at| at <= self.now);

        if !self.look && !due && self.sighted == sighted {
            return false;
        }
        self.look = false;
        self.sighted = sighted;

        self.act(Action::Sight {
            session: self.state.selected.clone(),
            seq: seen,
            now_ms: self.now as f64,
            wall_ms: Some(wall()),
            away,
            notify: self.rings,
        });
        true
    }

    fn expire(&mut self) -> bool {
        let over = |at: u64| at <= self.now;
        let mut changed = self.retry_at.is_some();

        if self.said.as_ref().is_some_and(|(_, at)| over(*at)) {
            self.said = None;
            changed = true;
        }
        if self.stands.is_some_and(|(_, at)| over(at)) {
            self.stands = None;
            self.state.notice = None;
            changed = true;
        }
        changed
    }

    // ---- what the coordinator answers ----

    pub fn act(&mut self, action: Action) {
        if action.is_intent() {
            self.said = None;
        }
        let answer = self.core.apply(action);
        self.take(answer);
    }

    fn take(&mut self, answer: Answer) {
        let Answer {
            up,
            mut state,
            recorded,
            submitted,
            refused,
            returned,
            ask,
            insert,
            drafts,
            conflicts,
            draft_failed,
            notify,
            upload_tag: _,
            reconnect: _,
        } = answer;

        for (old, new) in recorded {
            if let Some(open) = self.folds.remove(&old) {
                self.folds.insert(new, open);
            }
        }

        let before = self.state.selected.clone();
        if let Some(sessions) = state.sessions.take() {
            self.sessions = sessions;
        }
        if let Some(known) = state.known.take() {
            self.drafts.keep(&known);
        }
        if let Some(blocks) = state.blocks.take() {
            self.blocks = blocks;
        }
        if let Some(loadable) = state.loadable.take() {
            self.loadable = loadable;
        }
        if let Some(notices) = state.notices.take() {
            self.notices = notices;
        }
        self.state = state;

        if self.state.connection == "online" {
            self.fails = 0;
            self.gone.clear();
        }
        self.stand();
        self.retry_at = (self.state.retry.as_ref()).map(|retry| self.now + retry.in_ms);

        if before != self.state.selected {
            self.opened();
        }

        let shown = self.here().to_owned();
        let mut rewritten = false;

        if submitted {
            self.drafts.sent(&shown);
            rewritten = true;
        }
        for draft in drafts {
            let caret = drafts::bytes(&draft.text, draft.caret);

            if draft.own {
                self.drafts
                    .own(&draft.session, draft.text, draft.revision, self.now);
            } else {
                rewritten |= self
                    .drafts
                    .adopt(&draft.session, draft.text, caret, draft.revision)
                    && draft.session == shown;
            }
        }
        for held in conflicts {
            let caret = drafts::bytes(&held.text, held.caret);

            if self
                .drafts
                .join(&held.session, held.text, caret, held.revision, self.now)
            {
                self.say("another client wrote here too: both are kept");
            }
            rewritten |= held.session == shown;
        }
        for session in draft_failed {
            if !self.drafts.refused(&session, self.now) {
                self.say("this draft is not saved: the owner did not take it");
            }
        }
        let (rewound, back): (Option<_>, _) = match returned {
            Some(one) if one.why == "rewound" => (Some(one), None),
            other => (None, other),
        };
        if let Some(one) = rewound {
            let recalled = one.recalled == Some(true);
            self.drafts
                .went_back(&one.session, &one.text, recalled, self.now);
            rewritten |= one.session == shown;
        }
        for (session, text) in [
            refused.map(|refused| (refused.session, refused.text)),
            back.map(|back| (back.session, back.text)),
        ]
        .into_iter()
        .flatten()
        {
            self.drafts.give_back(&session, &text, self.now);
            rewritten |= session == shown;
        }

        if rewritten {
            self.reload();
            self.keep_new();
        }
        if let Some(insert) = insert {
            self.edit.insert(&insert);
            self.written();
        }
        if let Some(ask) = ask {
            let now = (self.state.settings.as_ref()).and_then(|settings| match ask.name {
                "effort" => settings.effort.now.as_deref(),
                "profile" => settings.profile.now.as_deref(),
                "zoom" => Some(self.state.zoom),
                _ => None,
            });
            let own = ask.now.clone();
            self.palette = Some(Palette::ask(ask, own.as_deref().or(now)));
        }
        self.rung.extend(notify);

        self.send(up);
    }

    fn send(&mut self, lines: Vec<String>) {
        let Some(link) = &self.link else {
            return;
        };
        if lines.into_iter().any(|line| !link.send(line)) {
            self.lose("the owner took no more: the link was full".into());
        }
    }

    /// The notice stands from when it is first read, and a new one starts over.
    fn stand(&mut self) {
        let standing = self.stands;

        self.stands = self.state.notice.as_ref().and_then(|notice| {
            standing
                .filter(|(id, _)| *id == notice.id)
                .or_else(|| Some((notice.id, self.now + notice.in_ms?)))
        });
    }

    /// Another session is on screen.
    fn opened(&mut self) {
        self.at_bottom = true;
        self.following = true;
        self.settling = 0;
        self.folds.clear();

        if self.opening == Some(Opening::Making)
            && let Some(session) = self.state.selected.clone()
        {
            self.drafts.settle_new(&session);
            self.opening = Some(Opening::Made(session));
        }
        self.reload();
    }

    // ---- what is written ----

    /// The session on screen, or the one that is not made yet.
    pub fn here(&self) -> &str {
        self.state.selected.as_deref().unwrap_or(NEW)
    }

    fn reload(&mut self) {
        let draft = self.drafts.get(self.here());

        if self.edit.text != draft.text {
            let focused = self.edit.focused;
            self.edit = TextEdit::new(draft.text);
            self.edit.focused = focused;
            self.edit.set_caret(draft.caret);
        }
    }

    /// The field changed.
    pub fn written(&mut self) {
        let here = self.here().to_owned();
        self.drafts
            .write(&here, &self.edit.text, self.edit.focus, self.now);
        if here == NEW {
            self.keep_new();
        }
    }

    fn keep_new(&self) {
        platform::keep_new(&self.drafts.get(NEW).text);
    }

    /// Gives the keyboard to the field. On a phone it would cover half of what
    /// the person came to read, so there the field is pressed instead.
    pub fn compose(&self, tx: &mut Tx) {
        if !self.narrow.get() {
            tx.focus(COMPOSER, false);
        }
    }

    fn save(&mut self) {
        if self.state.connection != "online" {
            return;
        }

        for (session, save) in self.drafts.take_due(self.now) {
            self.act(Action::Draft {
                session,
                caret: drafts::units(&save.text, save.caret),
                text: save.text,
                from: save.from,
            });
        }
    }

    // ---- what the person does ----

    pub fn select(&mut self, session: Option<String>) {
        self.opening = None;
        self.palette = None;
        self.roster = false;
        self.act(Action::Select { session });
    }

    /// Whether Enter has something to do.
    pub fn sendable(&self) -> bool {
        let written = !self.edit.text.trim().is_empty();
        let files = !self.state.attachments.is_empty() || !self.held.is_empty();

        self.state.connection == "online"
            && self.opening.is_none()
            && !self.state.uploading
            && (written || files || self.state.can_continue || self.state.can_steer)
    }

    pub fn submit(&mut self) {
        if !self.sendable() {
            return;
        }
        self.written();
        self.following = true;
        platform::may_ring();

        match self.state.selected.clone() {
            Some(session) => {
                let text = self.edit.text.clone();
                let bare = text.trim().is_empty() && self.state.attachments.is_empty();

                self.act(match bare && self.state.can_steer {
                    true => Action::Steer { session },
                    false => Action::Send { session, text },
                });
            }
            None => {
                self.opening = Some(Opening::Making);
                self.act(Action::Create);

                if !self.state.creating {
                    self.opening = None;
                }
            }
        }
    }

    /// What sending does now.
    pub fn sends(&self) -> &'static str {
        let bare = self.edit.text.trim().is_empty() && self.state.attachments.is_empty();

        match (bare, self.state.can_steer, self.state.can_continue) {
            (true, true, _) => "Send now",
            (true, false, true) => "Continue",
            _ => "Send",
        }
    }

    /// The files the next prompt carries, each with the slot it stands in: one
    /// held for a session that is not made has none yet.
    pub fn files(&self) -> Vec<(String, Slot)> {
        let held = self.held.iter().enumerate();
        let held = held.map(|(at, file)| (file.name().to_owned(), Slot::Held(at)));

        (self.state.attachments.iter())
            .map(|file| (file.name.clone(), Slot::Sent(file.slot)))
            .chain(held)
            .collect()
    }

    pub fn detach(&mut self, slot: Slot) {
        match slot {
            Slot::Held(at) if at < self.held.len() => {
                self.held.remove(at);
            }
            Slot::Held(_) => {}
            Slot::Sent(slot) => {
                if let Some(session) = self.state.selected.clone() {
                    self.act(Action::Detach {
                        session,
                        id: None,
                        slot: Some(slot),
                    });
                }
            }
        }
    }

    /// Takes a prompt that waited for its session one step further.
    fn advance(&mut self) {
        if self.opening.is_none() {
            return;
        }
        if self.state.connection != "online" {
            self.opening = None;
            return;
        }

        match self.opening.clone() {
            Some(Opening::Making) if !self.state.creating && self.state.selected.is_none() => {
                self.opening = None;
            }
            Some(Opening::Made(session)) if self.state.ready => {
                self.opening = Some(Opening::Sending(session));
                let held = std::mem::take(&mut self.held);
                self.attach(&held);
            }
            Some(Opening::Sending(session)) if !self.state.uploading => {
                self.opening = None;
                let text = self.edit.text.clone();

                if !text.trim().is_empty() || !self.state.attachments.is_empty() {
                    self.act(Action::Send { session, text });
                }
            }
            _ => {}
        }
    }

    pub fn attach(&mut self, files: &[FileHandle]) {
        let Some(session) = self.state.selected.clone() else {
            self.held.extend_from_slice(files);
            return;
        };

        for file in files {
            if let Err(why) = self.upload(&session, file) {
                self.say(format!("not attached: {}: {why}", file.name()));
            }
        }
    }

    fn upload(&mut self, session: &str, file: &FileHandle) -> Result<(), String> {
        fits(file)?;

        let answer = self.core.apply(Action::StartUpload {
            session: session.to_owned(),
            name: file.name().to_owned(),
        });
        let tag = answer.upload_tag;
        self.take(answer);

        // Refused, the coordinator said why itself.
        let (Some(tag), Some(link)) = (tag, &self.link) else {
            return Ok(());
        };
        let sent = link.upload(Upload {
            tag,
            session: session.to_owned(),
            file: file.clone(),
        });
        if sent.is_err() {
            self.act(Action::CancelUpload { tag });
        }
        sent
    }

    pub fn stop(&mut self) {
        if let (Some(session), Some(token)) =
            (self.state.selected.clone(), self.state.stop_token.clone())
        {
            self.act(Action::Stop { session, token });
        }
    }

    pub fn answer(&mut self, allow: bool) {
        let (Some(session), Some(question)) = (self.state.selected.clone(), &self.state.question)
        else {
            return;
        };
        let token = question.token.clone();
        // What is written goes with a refusal, as the reason for it.
        let note = Some(self.edit.text.trim().to_owned()).filter(|note| !allow && !note.is_empty());

        if note.is_some() {
            self.edit.clear();
            self.written();
        }
        self.act(Action::Answer {
            session,
            token,
            allow,
            note,
        });
    }

    pub fn review(&mut self, way: ReviewWay) {
        if let (Some(session), Some(question)) = (self.state.selected.clone(), &self.state.question)
        {
            let token = question.token.clone();
            self.act(Action::Review {
                session,
                token,
                way,
            });
        }
    }

    /// Takes a theme or what rings, and keeps it where this window's choices
    /// are kept.
    pub fn prefer(&mut self, theme: Theme, rings: Rings) {
        (self.theme, self.rings) = (theme, rings);
        self.look = true;
        platform::keep(theme, rings);
    }

    /// Asks what was spent, as `choose` has it.
    pub fn spent(&mut self, choose: impl FnOnce(&mut Usage)) {
        let Some(wake) = self.wake.clone() else {
            return;
        };
        let usage = self.usage.get_or_insert_with(Usage::new);

        choose(usage);
        usage.ask(&self.launch, move || wake());
    }

    /// Runs a command of the palette, or shows that it has nothing to ask.
    pub fn run(&mut self, name: &str, arg: Option<String>) {
        self.palette = None;
        self.act(Action::Run {
            name: name.to_owned(),
            arg,
        });
    }

    /// Takes the text of a prompt whose session is gone.
    pub fn recover(&mut self) {
        if let Some(text) = self.state.recovered.as_ref().map(|lost| lost.text.clone()) {
            let here = self.here().to_owned();
            self.drafts.give_back(&here, &text, self.now);
            self.reload();
            self.act(Action::DismissRecovered);
        }
    }

    // ---- the conversation ----

    pub fn is_open(&self, block: &BlockOut) -> bool {
        self.folds.get(&block.id).copied().unwrap_or(block.open)
    }

    /// Opens or closes what a block holds, and leaves the view where it is:
    /// following the end would carry the row out from under the pointer.
    pub fn toggle(&mut self, id: &str) {
        let Some(open) = (self.blocks.iter())
            .find(|block| block.id == id)
            .map(|block| self.is_open(block))
        else {
            return;
        };
        self.folds.insert(id.to_owned(), !open);
        self.following = false;
        self.settling = SETTLING;
    }

    /// Whether a block's line opens onto something.
    pub fn folds(&self, block: &BlockOut) -> bool {
        block.group || (FOLDING.contains(&block.kind.as_str()) && !block.text.is_empty())
    }

    pub fn fold_all(&mut self, open: bool) {
        let folding = (self.blocks.iter()).filter(|block| self.folds(block));
        self.folds = folding.map(|block| (block.id.clone(), open)).collect();
        self.following = false;
        self.settling = SETTLING;
    }

    /// The view reached the end or left it.
    pub fn at_bottom(&mut self, at: bool) {
        self.at_bottom = at;
        if self.settling == 0 {
            self.following = at;
        }
        self.look = true;
    }

    /// The blocks that show, each unless something above it is closed.
    pub fn showing(&self) -> Vec<&BlockOut> {
        let mut closed = None;
        let mut ids = HashSet::new();

        self.blocks
            .iter()
            .filter(|block| {
                if closed.is_some_and(|depth| block.depth > depth) {
                    return false;
                }
                closed = (block.group && !self.is_open(block)).then_some(block.depth);
                ids.insert(&block.id)
            })
            .collect()
    }

    // ---- words of this window's own ----

    pub fn say(&mut self, text: impl Into<String>) {
        self.said = Some((text.into(), self.now + 6_000));
    }

    /// What the session on screen is called.
    pub fn title(&self) -> String {
        let shown = self.state.selected.as_deref();

        (self.sessions.iter())
            .find(|row| Some(row.id.as_str()) == shown)
            .map_or_else(|| "New session".into(), |row| title(row).to_owned())
    }

    /// What the session runs on, or what the next one made will.
    pub fn runs_on(&self) -> String {
        if let Some(meta) = &self.state.meta {
            return meta.clone();
        }
        let Some(settings) = &self.state.settings else {
            return String::new();
        };

        [&settings.profile.now, &settings.effort.now]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" · ")
    }

    /// What is happening: to the link where there is none, or to the turn.
    pub fn doing(&self) -> String {
        match self.state.connection {
            "online" => {}
            "incompatible" => return "another version of lh".into(),
            _ if self.gone.is_empty() => return "connecting".into(),
            _ => return "not connected".into(),
        }

        if let (Some(retry), Some(at)) = (&self.state.retry, self.retry_at) {
            let left = at.saturating_sub(self.now).div_ceil(1000);
            return format!("attempt {} in {left}s", retry.attempt);
        }
        if self.state.uploading {
            return "sending a file".into();
        }
        (self.state.phase.as_ref()).map_or_else(String::new, |phase| phase.label.clone())
    }

    /// The line above the field: what went wrong and still is, or what was
    /// just said.
    pub fn standing(&self) -> Option<(String, bool)> {
        let gone = (!self.gone.is_empty()).then(|| (self.gone.clone(), true));

        (self
            .notice()
            .map(|(text, trouble)| (text.to_owned(), trouble)))
        .or(gone)
        .or_else(|| Some((self.state.fault.clone()?, true)))
    }

    /// The one line above the field, and whether it is trouble.
    fn notice(&self) -> Option<(&str, bool)> {
        self.said
            .as_ref()
            .map(|(text, _)| (text.as_str(), true))
            .or_else(|| {
                let notice = self.state.notice.as_ref()?;
                Some((notice.text.as_str(), notice.severity == "problem"))
            })
    }

    /// Saves what is unsaved and waits a moment for it to go.
    pub fn leave(&mut self) {
        platform::keep_new(&self.drafts.get(NEW).text);
        self.written();
        self.drafts.hurry(false);
        self.save();

        if let Some(link) = self.link.take() {
            link.finish();
        }
    }
}

/// Why a file is not one that goes, where its handle can tell.
fn fits(file: &FileHandle) -> Result<(), String> {
    if file.path().is_some_and(|path| !path.is_file()) {
        return Err("it is not a file".into());
    }
    if file.size().is_some_and(|size| size > UPLOAD_LIMIT as u64) {
        return Err(format!("it is over {} MiB", UPLOAD_LIMIT / 1024 / 1024));
    }
    Ok(())
}

/// The session an address names in its fragment.
fn named(url: &str) -> Option<String> {
    let (_, name) = url.split_once('#')?;
    let name = name.replace("%2F", "/").replace("%2f", "/");

    Some(name).filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests;
