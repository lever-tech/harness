//! One session as this client holds it.
//!
//! The app shows one and keeps the others as they were left: the draft,
//! the place in the history, a question put off. Each follows its session
//! whether it is shown or not, so coming back asks the owner for nothing.
use super::Intent;
use crate::{
    command::Focus,
    composer::Composer,
    error_words,
    outline::Outline,
    page::{self, Key},
    withdrawn_own,
};
use lh_core::argv::Shell;
use lh_front::Line;
use lh_session::{
    client::{EventOutcome, PageOutcome, TrackedMirror, WantStep, WindowLimits},
    protocol::{Event, Mirror, WireError},
    record::{Record, Seq},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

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
    pub(super) tracked: TrackedMirror,
    pub(super) outline: Outline<page::Key, Line>,
    /// The zoom its folds were made at.
    pub(super) zoom: page::Zoom,
    pub(super) composer: Composer,
    /// Where the keys go when no menu and no question takes them: the
    /// draft or the history.
    pub(super) base: Focus,
    /// The call whose question the person put off.
    pub(super) deferred: Option<String>,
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
    /// Why the person wants to see further back than the window goes.
    pub(super) fetch: Fetch,
    /// When the person last left it, as the app counts its leavings.
    pub(super) left: u64,
    /// It was left long ago and is not followed until it is shown again:
    /// the owner serves only so many sessions to one client.
    resting: bool,
}

impl View {
    pub(super) fn new(session: String) -> Self {
        Self {
            tracked: TrackedMirror::new(session.clone(), WindowLimits::default()),
            session,
            outline: Outline::default().with_tail_space(),
            zoom: page::Zoom::default(),
            composer: Composer::new(),
            base: Focus::Composer,
            deferred: None,
            rewinding: None,
            warming: None,
            withdrawing: BTreeSet::new(),
            rows: 0,
            fetch: Fetch::None,
            left: 0,
            resting: false,
        }
    }

    pub(super) fn mirror(&self) -> &Mirror {
        self.tracked.mirror()
    }

    /// The call of the question that waits on this person: one they have
    /// answered only waits on the owner.
    pub(super) fn question(&self) -> Option<&str> {
        self.tracked.question()
    }

    /// Takes what the owner says of the session, at `now_ms`. What comes
    /// back is for the person to read.
    pub(super) fn event(&mut self, event: Event, client: &str, now_ms: u64) -> Option<String> {
        if let Event::Head { catchup, .. } = &event {
            for record in catchup {
                if matches!(**record, Record::Rewind { .. })
                    && let Some((_, draft)) = self.rewinding.take()
                {
                    self.restore(draft);
                }
            }
        }

        let in_order_record = matches!(
            &event,
            Event::Record { seq, .. }
                if self.tracked.has_head() && *seq == self.mirror().history().next()
        );

        // The session went back: the prompt that stood there is the
        // person's to send again, unless they have begun another.
        let rewound = in_order_record
            && matches!(&event, Event::Record { record, .. }
                if matches!(**record, Record::Rewind { .. }));
        if rewound && let Some((_, draft)) = self.rewinding.take() {
            self.restore(draft);
        }

        // Prompts that waited were given back: this client's, or any this
        // client asked to withdraw, are the person's to send again.
        let told = match &event {
            Event::Record { record, .. } if in_order_record => match &**record {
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
                    let manual = !asked.is_empty() || self.mirror().status.is_some();

                    match withdrawn_own(&self.mirror().glance.queue, inputs, client, &asked) {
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
        let glance = &self.mirror().glance;
        let (shells, profile) = (glance.shells.clone(), glance.profile.clone());
        let off = glance.off.clone();

        let live_reply = !self.mirror().stream.is_empty();
        let recorded = page::recorded(self.mirror(), &event);

        match self.tracked.apply_event(event, Some(client), now_ms, None) {
            EventOutcome::Ignored => return None,
            EventOutcome::Gap => {
                if live_reply {
                    self.finish_reply(&[]);
                }
                return None;
            }
            EventOutcome::Applied { .. } => {}
        }

        let queue = &self.tracked.mirror().glance.queue;
        self.withdrawing
            .retain(|id| queue.iter().any(|input| input.id == *id));

        if live_reply && self.mirror().stream.is_empty() {
            self.finish_reply(&recorded);
        }

        // What the session goes on with changed: whoever asked for it,
        // it is said to whoever looks.
        let glance = &self.mirror().glance;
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
        if self.mirror().question.is_none() {
            self.deferred = None;
        }

        told
    }

    /// The session accepted what was sent under `tag`: no need to resend it.
    pub(super) fn sent_done(&mut self, tag: u64) {
        self.tracked.settle_done(tag);
    }

    /// The session did not take what was sent under `tag`. A prompt comes
    /// back to the person.
    pub(super) fn refused(&mut self, tag: u64, error: &WireError) -> Option<String> {
        let why = error_words(error);

        if let Some(sent) = self.tracked.settle_failed(tag) {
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
        if !self.mirror().stream.is_empty() {
            self.finish_reply(&[]);
        }
        self.tracked.lose();
        self.fetch = Fetch::None;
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
        self.tracked.follows()
    }

    /// Takes the records asked for with `tag`. Returns whether `tag` was
    /// this view's request.
    pub(super) fn page(
        &mut self,
        tag: u64,
        from: Seq,
        records: Vec<Arc<Record>>,
        client: &str,
    ) -> bool {
        match self
            .tracked
            .apply_page(tag, from, records, Some(client), None)
        {
            PageOutcome::Unmatched => false,
            PageOutcome::Applied { advanced } => {
                if self.fetch == Fetch::Page || !advanced {
                    self.fetch = Fetch::None;
                }
                true
            }
            PageOutcome::Disjoint | PageOutcome::Oversize => {
                self.fetch = Fetch::None;
                true
            }
        }
    }

    /// Whether `tag` was this view's request, which is then answered.
    pub(super) fn settle(&mut self, tag: u64) -> bool {
        let own = self.tracked.settle_read_failed(tag);

        if own {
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

        match self.tracked.next_request(tag, self.fetch != Fetch::None) {
            WantStep::Send(up) => intents.push(Intent::Send(up)),
            WantStep::Capped => self.fetch = Fetch::None,
            WantStep::Idle => {}
        }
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

#[cfg(test)]
mod tests {
    use super::View;
    use lh_core::record::InputOrigin;
    use lh_session::{
        protocol::{Event, Glance, Runtime},
        record::{Accepted, Record},
    };
    use std::sync::Arc;

    const CLIENT: &str = "0123456789abcdef";

    fn head(next: u64) -> Event {
        Event::Head {
            next,
            glance: Box::new(Glance::default()),
            status: None,
            runtime: Runtime::default(),
            catchup: Vec::new(),
        }
    }

    #[test]
    fn ignored_and_gap_records_do_not_mutate_rewinding_withdrawing_or_draft() {
        let mut view = View::new("s1".into());
        view.rewinding = Some((1, "keep rewind draft".into()));
        view.withdrawing.insert(7);

        // Before Head: Event::Record is Ignored and must not touch rewinding/withdrawing/draft.
        assert_eq!(
            view.event(
                Event::Record {
                    seq: 0,
                    record: Arc::new(Record::Rewind { to: 0 }),
                },
                CLIENT,
                0,
            ),
            None
        );
        assert!(view.rewinding.is_some());
        assert!(view.composer.is_empty());

        // Receive Head at seq=1 with a queued prompt.
        let mut glance = Glance::default();
        glance.queue.push(Accepted {
            id: 7,
            client: CLIENT.into(),
            key: 1,
            text: "queued".into(),
            own: None,
            files: Vec::new(),
            at_ms: 0,
            origin: InputOrigin::View,
        });
        view.event(
            Event::Head {
                next: 1,
                glance: Box::new(glance),
                status: None,
                runtime: Runtime::default(),
                catchup: Vec::new(),
            },
            CLIENT,
            10,
        );

        // Out-of-order Record::Withdrawn (Gap) must not remove from withdrawing or restore draft.
        assert_eq!(
            view.event(
                Event::Record {
                    seq: 99,
                    record: Arc::new(Record::Withdrawn { inputs: vec![7] }),
                },
                CLIENT,
                20,
            ),
            None
        );
        assert!(view.withdrawing.contains(&7));
        assert!(view.rewinding.is_some());
        assert!(view.composer.is_empty());

        // Re-subscribe cleanly and verify in-order Rewind still works.
        view.event(head(1), CLIENT, 30);
        view.event(
            Event::Record {
                seq: 1,
                record: Arc::new(Record::Rewind { to: 0 }),
            },
            CLIENT,
            40,
        );
        assert!(view.rewinding.is_none());
        assert_eq!(view.composer.text(), "keep rewind draft");
    }
}
