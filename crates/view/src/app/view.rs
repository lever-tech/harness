//! One session as this client holds it.
//!
//! The app shows one and keeps the others as they were left: the draft,
//! the place in the history, a question put off. Each follows its session
//! whether it is shown or not, so coming back asks the owner for nothing.
use super::Intent;
use crate::{
    command::Focus,
    composer::Composer,
    outline::Outline,
    page::{self, Key},
};
use lh_core::{argv::Shell, conversation::Message};
use lh_front::Line;
use lh_session::{
    protocol::{Event, Mirror, PAGE_RECORDS, Up, Want, WireError},
    record::{Record, Seq},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// Records read back at a time: the most the owner gives in one page.
const PAGE: usize = PAGE_RECORDS;

/// Why this view is asking the owner for earlier records.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Fetch {
    /// No extra page requested beyond the initial window.
    #[default]
    None,
    /// Fetch one more page (scroll near top, step up near top, or search).
    Page,
    /// Keep fetching until record 0 arrives (`g g`).
    First,
    /// Keep fetching until a prompt before the cursor arrives (`[ [`).
    PrevPrompt,
}

pub(super) struct View {
    pub(super) session: String,
    pub(super) mirror: Mirror,
    pub(super) outline: Outline<page::Key, Line>,
    /// The zoom its folds were made at.
    pub(super) zoom: page::Zoom,
    pub(super) composer: Composer,
    /// Where the keys go when no menu and no question takes them: the
    /// draft or the history.
    pub(super) base: Focus,
    /// The call whose question the person put off.
    pub(super) deferred: Option<String>,
    /// The call whose question the person answered, until the owner takes
    /// the question away: it is not theirs to answer again.
    pub(super) answered: Option<String>,
    /// A rewind asked for under this key, and the prompt that comes back
    /// to the draft once the session has gone back.
    pub(super) rewinding: Option<(u64, String)>,
    /// The warm asked for this session and not answered yet.
    pub(super) warming: Option<u64>,
    /// The queued prompts this client asked to take back.
    pub(super) withdrawing: BTreeSet<u64>,
    /// The rows the history had on the last screen: what a page of
    /// scrolling is.
    pub(super) rows: usize,
    /// A subscription was asked for and has not begun.
    subscribing: bool,
    /// The page asked for and not answered yet.
    reading: Option<u64>,
    /// Why the person wants to see further back than the window goes.
    pub(super) fetch: Fetch,
    /// The last prompt sent, until the session has it: to give back if
    /// the session refuses it, and to send again if the connection went.
    pub(super) sent: Option<Sent>,
    /// When the status last changed, on the clock `screen` is given.
    pub(super) status_ms: u64,
    /// The last end of a turn this client said was looked at.
    pub(super) seen: Option<Seq>,
    /// When the person last left it, as the app counts its leavings.
    pub(super) left: u64,
    /// It was left long ago and is not followed until it is shown again:
    /// the owner serves only so many sessions to one client.
    resting: bool,
}

/// A prompt as it left: the draft, and the files it names.
pub(super) struct Sent {
    pub(super) tag: u64,
    pub(super) key: u64,
    pub(super) text: String,
    pub(super) load: Vec<String>,
}

impl Sent {
    /// What is sent to `session`, the first time and any other.
    pub(super) fn prompt(&self, session: &str) -> Up {
        Up::Prompt {
            tag: self.tag,
            session: session.into(),
            key: self.key,
            text: self.text.clone(),
            load: self.load.clone(),
        }
    }
}

impl View {
    pub(super) fn new(session: String) -> Self {
        Self {
            session,
            mirror: Mirror::new(PAGE),
            outline: Outline::default().with_tail_space(),
            zoom: page::Zoom::default(),
            composer: Composer::new(),
            base: Focus::Composer,
            deferred: None,
            answered: None,
            rewinding: None,
            warming: None,
            withdrawing: BTreeSet::new(),
            rows: 0,
            subscribing: false,
            reading: None,
            fetch: Fetch::None,
            sent: None,
            status_ms: 0,
            seen: None,
            left: 0,
            resting: false,
        }
    }

    /// The call of the question that waits on this person: one they have
    /// answered only waits on the owner.
    pub(super) fn question(&self) -> Option<&str> {
        let call = self.mirror.question.as_ref()?.call.as_str();

        (self.answered.as_deref() != Some(call)).then_some(call)
    }

    /// Takes what the owner says of the session, at `now_ms`. What comes
    /// back is for the person to read.
    pub(super) fn event(&mut self, event: Event, client: &str, now_ms: u64) -> Option<String> {
        if let Event::Head { catchup, .. } = &event {
            self.subscribing = false;
            for record in catchup {
                if let Record::Input(input) = &**record
                    && input.client == client
                {
                    self.sent.take_if(|sent| sent.key == input.key);
                }
                if matches!(**record, Record::Rewind { .. })
                    && let Some((_, draft)) = self.rewinding.take()
                {
                    self.restore(draft);
                }
            }
        }
        if matches!(event, Event::Head { .. } | Event::Status { .. }) {
            self.status_ms = now_ms;
        }

        // The session has the prompt: it need not go again.
        if let Event::Record { record, .. } = &event
            && let Record::Input(input) = &**record
            && input.client == client
        {
            self.sent.take_if(|sent| sent.key == input.key);
        }

        // The session went back: the prompt that stood there is the
        // person's to send again, unless they have begun another.
        let rewound = matches!(&event, Event::Record { record, .. }
            if matches!(**record, Record::Rewind { .. }));
        if rewound && let Some((_, draft)) = self.rewinding.take() {
            self.restore(draft);
        }

        // Prompts that waited were given back: this client's, or any this
        // client asked to withdraw, are the person's to send again.
        let told = match &event {
            Event::Record { record, .. } => match &**record {
                Record::Withdrawn { inputs } => {
                    let mut asked = BTreeSet::new();
                    for id in inputs {
                        if self.withdrawing.remove(id) {
                            asked.insert(*id);
                        }
                    }

                    // A failed or stopped turn appends `Done` (clearing `status`)
                    // before withdrawing waiting prompts; withdrawal while a turn
                    // is still running is manual, whether by this client or another.
                    let manual = !asked.is_empty() || self.mirror.status.is_some();

                    match self.given_back(inputs, client, &asked) {
                        Some(text) => {
                            let restored = self.restore(text);
                            Some(match (manual, restored) {
                                (true, true) => "withdrawn: back in the draft".into(),
                                (true, false) => "withdrawn".into(),
                                (false, true) => {
                                    "not sent, the turn did not end well: back in the draft".into()
                                }
                                (false, false) => {
                                    "not sent, the turn did not end well: recall has it".into()
                                }
                            })
                        }
                        None => None,
                    }
                }
                _ => None,
            },
            _ => None,
        };

        let live = matches!(event, Event::Record { .. });
        let glance = &self.mirror.glance;
        let (shells, profile) = (glance.shells.clone(), glance.profile.clone());
        let off = glance.off.clone();

        let live_reply = !self.mirror.stream.is_empty();
        let recorded = page::recorded(&self.mirror, &event);
        self.mirror.apply(event);

        let queue = &self.mirror.glance.queue;
        self.withdrawing
            .retain(|id| queue.iter().any(|input| input.id == *id));

        if live_reply && self.mirror.stream.is_empty() {
            self.finish_reply(&recorded);
        }

        // What the session goes on with changed: whoever asked for it,
        // it is said to whoever looks.
        let glance = &self.mirror.glance;
        let was = |shell: &&Shell| shells.iter().find(|was| was.name == shell.name);
        let moved = |shell: &&Shell| was(shell).is_some_and(|was| was != *shell);
        let moved = glance.shells.iter().find(moved);
        let switched = !profile.is_empty() && profile != glance.profile;
        let turned = turned(&off, &glance.off);

        let told = match (moved, live) {
            (_, true) if switched => Some(format!("the profile is now {}", glance.profile)),
            (_, true) if turned.is_some() => turned,
            (Some(shell), true) => {
                let Shell { name, .. } = shell;

                Some(format!("{name} now runs commands as `{}`", shell.display()))
            }
            _ => told,
        };

        // A later call may bear the same name: only the question still
        // standing is the one answered or put off.
        if self.mirror.question.is_none() {
            self.answered = None;
            self.deferred = None;
        }

        told
    }

    /// What `client` wrote (or asked to withdraw) of the queued prompts `inputs` gives back.
    fn given_back(&self, inputs: &[u64], client: &str, asked: &BTreeSet<u64>) -> Option<String> {
        let queue = self.mirror.glance.queue.iter();
        let own = queue.filter(|input| {
            (input.client == client || asked.contains(&input.id)) && inputs.contains(&input.id)
        });
        let texts: Vec<&str> = own
            .map(|input| Message::written(&input.text, input.own))
            .collect();

        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }

    /// The session accepted what was sent under `tag`: no need to resend it.
    pub(super) fn sent_done(&mut self, tag: u64) {
        self.sent.take_if(|sent| sent.tag == tag);
    }

    /// The session did not take what was sent under `tag`. A prompt comes
    /// back to the person.
    pub(super) fn refused(&mut self, tag: u64, error: &WireError) -> Option<String> {
        let why = worded(error);

        if let Some(sent) = self.sent.take_if(|sent| sent.tag == tag) {
            self.restore(sent.text);
            return Some(format!("not sent: {why}"));
        }
        if self.rewinding.take_if(|(asked, _)| *asked == tag).is_some() {
            return Some(format!("not done: {why}"));
        }
        if self.warmed(tag) {
            return Some(why);
        }

        None
    }

    /// Gives a prompt back to the draft, unless another was begun or it does not fit.
    fn restore(&mut self, text: String) -> bool {
        if self.composer.is_empty() && self.composer.set(text).is_ok() {
            self.base = Focus::Composer;
            return true;
        }

        false
    }

    fn finish_reply(&mut self, recorded: &[(Key, Key)]) {
        for from in [Key::Thinking, Key::Saying, Key::Calling] {
            let to = recorded
                .iter()
                .find(|(old, _)| *old == from)
                .map(|(_, to)| *to);
            let flip_default = from == Key::Thinking && self.zoom != page::Zoom::All;
            self.outline.finish(from, to, flip_default);
        }
    }

    /// The connection to the owner went: what was asked of it will not be
    /// answered, and the session is followed anew once there is one again.
    pub(super) fn lose(&mut self) {
        if !self.mirror.stream.is_empty() {
            self.finish_reply(&[]);
        }
        self.mirror.lose();
        self.subscribing = false;
        self.reading = None;
        self.fetch = Fetch::None;
        self.answered = None;
        self.warming = None;
        self.withdrawing.clear();
    }

    /// Whether the owner is asked about the session at all.
    pub(super) fn followed(&self) -> bool {
        !self.resting
    }

    /// Stops following the session, or follows it again. What the person
    /// left here stays: the draft, the place, what is open.
    pub(super) fn rest(&mut self, resting: bool) {
        if resting {
            self.lose();
        }
        self.resting = resting;
    }

    /// Whether the mirror is told what happens in the session: not before
    /// its subscription begins, nor after a record was missed.
    pub(super) fn follows(&self) -> bool {
        !matches!(self.mirror.want(false), Some(Want::Subscribe { .. }))
    }

    /// Takes the records asked for with `tag`. Returns whether `tag` was
    /// this view's request.
    pub(super) fn page(&mut self, tag: u64, from: Seq, records: Vec<Arc<Record>>) -> bool {
        if self.reading != Some(tag) {
            return false;
        }
        self.reading = None;

        let before = self.mirror.history().first();
        self.mirror.page(from, records);
        let after = self.mirror.history().first();

        if self.fetch == Fetch::Page || after == before {
            self.fetch = Fetch::None;
        }
        true
    }

    /// Whether `tag` was this view's request, which is then answered.
    pub(super) fn settle(&mut self, tag: u64) -> bool {
        let own = self.reading == Some(tag);

        if own {
            self.reading = None;
            self.fetch = Fetch::None;
        }
        own
    }

    /// Whether `tag` was this view's warm request, which is then answered.
    pub(super) fn warmed(&mut self, tag: u64) -> bool {
        self.warming.take_if(|asked| *asked == tag).is_some()
    }

    /// Asks the owner for what the mirror lacks, one request at a time,
    /// under the next of the client's tags.
    pub(super) fn want(&mut self, tag: &mut u64, intents: &mut Vec<Intent>) {
        if self.resting {
            return;
        }

        match self.mirror.want(self.fetch != Fetch::None) {
            Some(Want::Subscribe { after }) if !self.subscribing => {
                self.subscribing = true;
                intents.push(Intent::Send(Up::Subscribe {
                    session: self.session.clone(),
                    after,
                }));
            }

            Some(Want::Read { before, limit }) if self.reading.is_none() => {
                *tag += 1;
                self.reading = Some(*tag);
                intents.push(Intent::Send(Up::Read {
                    tag: *tag,
                    session: self.session.clone(),
                    before,
                    limit,
                }));
            }

            _ => {}
        }
    }
}

/// A refusal a person meets in the course of work, in words; any other by
/// its bounded single-line summary.
pub(super) fn worded(error: &WireError) -> String {
    match error.code.as_str() {
        "SessionBusy" => "the session is at work".into(),
        "NothingToContinue" => "nothing to go on with: the last answer was finished".into(),
        "NothingToRewind" => "that is where the session is".into(),
        "NothingToWarm" => "nothing to warm: the conversation has not begun".into(),
        _ => error.summary.clone(),
    }
}

/// What is off, by the tool it is of.
type Off = BTreeMap<String, BTreeSet<String>>;

/// What the person turned off or on, between what `was` off and what is
/// `now`.
fn turned(was: &Off, now: &Off) -> Option<String> {
    let pairs = |off: &Off| -> BTreeSet<(String, String)> {
        let pairs = off.iter().flat_map(|(tool, names)| {
            let named = names.iter();

            named.map(move |name| (tool.clone(), name.clone()))
        });

        pairs.collect()
    };
    let (was, now) = (pairs(was), pairs(now));

    if let Some((tool, name)) = now.difference(&was).next() {
        return Some(format!("{tool}: {name} is off for this conversation"));
    }
    let (tool, name) = was.difference(&now).next()?;

    Some(format!("{tool}: {name} is on again"))
}
