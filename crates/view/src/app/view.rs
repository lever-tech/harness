//! One session as this client holds it.
//!
//! The app shows one and keeps the others as they were left: the draft,
//! the place in the history, a question put off. Each follows its session
//! whether it is shown or not, so coming back asks the owner for nothing.
use super::Intent;
use crate::{
    composer::Composer,
    error_words,
    outline::Outline,
    page::{self, Key},
    reveal::Reveal,
    withdrawn_own,
};
use lh_core::{argv::Shell, media::Media};
use lh_front::Line;
use lh_session::{
    client::{EventOutcome, Mirror, PageOutcome, WantStep, encoded_bytes},
    protocol::{Attached, Event, WireError},
    record::{Record, Seq},
};

/// Side effects from applying one session `Event` that `App` handles.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct EventEffect {
    pub(super) told: Option<String>,
    pub(super) withdrawn_files: Vec<Media>,
}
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
    pub(super) mirror: Mirror,
    pub(super) outline: Outline<page::Key, Line>,
    /// The zoom its folds were made at.
    pub(super) zoom: page::Zoom,
    pub(super) composer: Composer,
    /// Calls whose questions the person put off in this view, keyed by
    /// asking session id (`session -> call_id`).
    pub(super) deferred: BTreeMap<String, String>,
    /// A rewind asked for under this key, and the prompt that comes back
    /// to the draft once the session has gone back.
    pub(super) rewinding: Option<(u64, String)>,
    /// The warm asked for this session and not answered yet.
    pub(super) warming: Option<u64>,
    /// The queued prompts this client asked to take back.
    pub(super) withdrawing: BTreeSet<u64>,
    /// Turn number for which a primary-only stop was already sent, so a
    /// follow-up Ctrl+C escalates to stopping children too.
    pub(super) stopped_run: Option<u64>,
    /// The rows the history had on the last screen: what a page of
    /// scrolling is.
    pub(super) rows: usize,
    /// How far this client has shown of what the session is saying now.
    pub(super) reveal: Reveal,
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
            mirror: Mirror::new(session.clone()),
            session,
            outline: Outline::default().with_tail_space(),
            zoom: page::Zoom::default(),
            composer: Composer::new(),
            deferred: BTreeMap::new(),
            rewinding: None,
            warming: None,
            withdrawing: BTreeSet::new(),
            stopped_run: None,
            rows: 0,
            reveal: Reveal::default(),
            fetch: Fetch::None,
            left: 0,
            resting: false,
        }
    }

    /// Takes what the owner says of the session, at `now_ms`. What comes
    /// back is for the person to read, plus any withdrawn media attachments.
    pub(super) fn event(&mut self, event: Event, client: &str, now_ms: u64) -> EventEffect {
        // A prompt the person is owed comes back to the draft only if they
        // have not begun another: what they wrote is not taken from them,
        // and recall holds the prompt.
        let mut owed = None;

        if let Event::Head { catchup, .. } = &event {
            for record in catchup {
                if matches!(**record, Record::Rewind { .. })
                    && let Some((_, draft)) = self.rewinding.take()
                    && !self.restore(draft)
                {
                    owed = Some("the prompt is in recall".to_owned());
                }
            }
        }

        let in_order_record = matches!(
            &event,
            Event::Record { seq, .. }
                if self.mirror.head().is_some() && *seq == self.mirror.history().next()
        );

        // The session went back: the prompt that stood there is the
        // person's to send again, unless they have begun another.
        let rewound = in_order_record
            && matches!(&event, Event::Record { record, .. }
                if matches!(**record, Record::Rewind { .. }));
        if rewound
            && let Some((_, draft)) = self.rewinding.take()
            && !self.restore(draft)
        {
            owed = Some("the prompt is in recall".to_owned());
        }

        // Prompts that waited were given back: this client's, or any this
        // client asked to withdraw, are the person's to send again.
        let mut withdrawn_files = Vec::new();
        let told = match &event {
            Event::Record { record, .. } if in_order_record => match &**record {
                Record::Withdrawn { inputs } => {
                    let given = withdrawn_own(&self.mirror, inputs, client, &self.withdrawing);

                    given.map(|given| {
                        let text_restored = if given.text.is_empty() {
                            false
                        } else {
                            self.restore(given.text)
                        };
                        let had_files = !given.files.is_empty();
                        withdrawn_files = given.files;
                        let restored = text_restored || had_files;
                        let manual = given.manual;
                        match (manual, restored) {
                            (true, true) => "withdrawn: back in the draft".into(),
                            (true, false) => "withdrawn".into(),
                            (false, true) => {
                                "not sent, the turn did not end well: back in the draft".into()
                            }
                            (false, false) => {
                                "not sent, the turn did not end well: recall has it".into()
                            }
                        }
                    })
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

        let bytes = match &event {
            Event::Record { record, .. } => encoded_bytes(record),
            Event::Head { catchup, .. } => encoded_bytes(catchup),
            _ => 0,
        };
        match self.mirror.apply(event, Some(client), now_ms, bytes) {
            EventOutcome::Ignored => return EventEffect::default(),
            EventOutcome::Gap => {
                if live_reply {
                    self.finish_reply(&[]);
                }
                return EventEffect::default();
            }
            EventOutcome::Applied { .. } => {}
        }

        // What the client has just learned of an arriving reply is what it
        // begins to show, at the pace the stream itself sets.
        self.reveal.observe(now_ms, &self.mirror.stream);

        let queue = &self.mirror.glance.queue;
        self.withdrawing
            .retain(|id| queue.iter().any(|input| input.id == *id));
        if self.mirror.status.is_none() {
            self.stopped_run = None;
        }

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

                Some(format!(
                    "{name} now runs commands as `{}`",
                    shell.display(glance.home.as_deref())
                ))
            }
            _ => told,
        };

        // A later call may bear the same name: only the question still
        // standing is the one answered or put off.
        if self.mirror.question.is_none() {
            self.deferred.remove(&self.session);
        }

        EventEffect {
            told: owed.or(told),
            withdrawn_files,
        }
    }

    /// The session accepted what was sent under `tag`: no need to resend it.
    /// Returns `true` if `tag` settled this view's pending prompt.
    pub(super) fn sent_done(&mut self, tag: u64) -> bool {
        self.mirror.settle(tag).is_some()
    }

    /// The session did not take what was sent under `tag`. A prompt comes
    /// back to the person, along with any files it carried.
    pub(super) fn refused(
        &mut self,
        tag: u64,
        error: &WireError,
    ) -> Option<(String, Vec<Attached>)> {
        let why = error_words(error);

        if let Some(sent) = self.mirror.settle(tag) {
            if !sent.text.is_empty() {
                self.restore(sent.text);
            }
            return Some((format!("not sent: {why}"), sent.files));
        }
        if self.rewinding.take_if(|(asked, _)| *asked == tag).is_some() {
            return Some((format!("not done: {why}"), Vec::new()));
        }
        if self.warmed(tag) {
            return Some((why, Vec::new()));
        }

        None
    }

    /// Gives a prompt back to the draft, unless another was begun or it does not fit.
    fn restore(&mut self, text: String) -> bool {
        if self.composer.is_empty() && self.composer.set(text).is_ok() {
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
            self.outline.finish(from, to);
        }
    }

    /// The connection to the owner went: what was asked of it will not be
    /// answered, and the session is followed anew once there is one again.
    pub(super) fn lose(&mut self) {
        if !self.mirror.stream.is_empty() {
            self.finish_reply(&[]);
        }
        self.mirror.lose();
        self.fetch = Fetch::None;
        self.warming = None;
        self.withdrawing.clear();
        self.stopped_run = None;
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

    /// Takes the records asked for with `tag`. Returns whether `tag` was
    /// this view's request.
    pub(super) fn page(
        &mut self,
        tag: u64,
        from: Seq,
        records: Vec<Arc<Record>>,
        client: &str,
    ) -> bool {
        let bytes = encoded_bytes(&records);
        match self.mirror.page(tag, from, records, Some(client), bytes) {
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
        let own = self.mirror.settle_read_failed(tag);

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
    /// under the next of the client's tags. A prompt that may have gone with
    /// an earlier connection goes again under its key, which the session
    /// takes once.
    pub(super) fn want(&mut self, tag: &mut u64, connections: u64, intents: &mut Vec<Intent>) {
        if self.resting {
            return;
        }
        if let Some(up) = self.mirror.replay_pending(tag, connections) {
            intents.push(Intent::Send(up));
        }

        match self.mirror.want(tag, self.fetch != Fetch::None) {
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
            )
            .told,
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
            )
            .told,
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
