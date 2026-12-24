//! One session as this client holds it.
//!
//! The app shows one and keeps the others as they were left: the draft,
//! the place in the history, a question put off. Each follows its session
//! whether it is shown or not, so coming back asks the owner for nothing.
use super::Intent;
use crate::composer::{Composer, Given};
use lh_client::{
    mirror::{EventOutcome, Mirror, PageOutcome, WantStep, encoded_bytes},
    protocol::{Attached, Event, WireError},
    record::{Record, Seq},
};
use lh_core::{argv::Shell, media::Media, tool::Builtin};
use lh_front::Line;
use lh_view::{
    error_words,
    outline::Outline,
    page::{self, Key},
    reveal::Reveal,
    withdrawn_own,
};

/// Where a prompt given back to the draft came to stand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Restored {
    /// The draft was empty, and is the text now.
    Alone,
    /// The draft had text: the text follows it, a blank line between.
    After,
    /// The two together would be over what a prompt may hold: the text is
    /// the person's to take from recall, and the draft is untouched.
    Unfit,
}

/// What this client knows of the session's draft: the text the owner holds
/// at which revision, and when the save of what is typed now falls due.
///
/// The owner holds one draft per session and takes a save only from that
/// draft: two connections typing at once join their texts instead of
/// replacing one another, and a draft another connection saved is taken here
/// only where nothing of this client's is unsaved.
#[derive(Default)]
pub(super) struct Drafted {
    /// The text the owner holds, as this client last knew it, and the
    /// revision it holds it under: what a save is written from.
    kept: String,
    revision: u64,
    /// The text of a save the owner has not answered yet. It is not sent
    /// twice for being unanswered, and an answer that did not keep it clears
    /// it so that it goes again.
    sent: Option<String>,
    /// The text the owner last refused, and how many times in a row: a draft
    /// it keeps refusing is tried again, further apart each time, and given
    /// up on rather than asked a thousand times.
    tried: String,
    tries: u32,
    /// When the save of what is typed now falls due, once it does.
    pub(super) due: Option<u64>,
}

/// What a save of the draft carries.
pub(super) struct Save {
    pub(super) text: String,
    /// Bytes from the beginning of the text.
    pub(super) caret: usize,
    /// The revision of the draft it was written from.
    pub(super) from: u64,
}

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
    /// Keep fetching while the timeline is open.
    Timeline,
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
    /// to the draft once the session has gone back: empty where none does.
    pub(super) rewinding: Option<(u64, String)>,
    /// The prompt the last rewind put in the draft. The next one takes it
    /// out again where nothing of it was changed.
    given: Option<String>,
    /// What the owner holds of the draft, and when what is typed is saved.
    pub(super) draft: Drafted,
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
    /// Where the light of each block of it stands, as this client has seen it.
    pub(super) shine: page::Shine,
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
            given: None,
            draft: Drafted::default(),
            warming: None,
            withdrawing: BTreeSet::new(),
            stopped_run: None,
            rows: 0,
            reveal: Reveal::default(),
            shine: page::Shine::default(),
            fetch: Fetch::None,
            left: 0,
            resting: false,
        }
    }

    /// Takes what the owner says of the session, at `now_ms`, as a client
    /// that recalls nothing takes it. What comes back is for the person to
    /// read, plus any withdrawn media attachments.
    #[cfg(test)]
    pub(super) fn event(&mut self, event: Event, client: &str, now_ms: u64) -> EventEffect {
        self.event_recalling(event, client, now_ms, &|_| false)
    }

    /// Takes what the owner says of the session, at `now_ms`. What comes back
    /// is for the person to read, plus any withdrawn media attachments.
    /// `recalled` says whether a prompt is one the owner recalls, which a
    /// rewind reads before it decides where the prompt goes.
    pub(super) fn event_recalling(
        &mut self,
        event: Event,
        client: &str,
        now_ms: u64,
        recalled: &dyn Fn(&str) -> bool,
    ) -> EventEffect {
        // A prompt the person is owed comes back to the draft only if they
        // have not begun another: what they wrote is not taken from them,
        // and recall holds the prompt.
        let mut owed = None;

        if let Event::Head { catchup, .. } = &event {
            for record in catchup {
                if matches!(**record, Record::Rewind { .. })
                    && let Some((_, draft)) = self.rewinding.take()
                {
                    owed = self.went_back(draft, recalled);
                }
            }
        }

        let in_order_record = matches!(
            &event,
            Event::Record { seq, .. }
                if self.mirror.head().is_some() && *seq == self.mirror.history().next()
        );

        // The session went back: the prompt that stood there is the
        // person's to send again, unless they have begun another. It was
        // journalled when it was sent, so recall reads it there.
        let rewound = in_order_record
            && matches!(&event, Event::Record { record, .. }
                if matches!(**record, Record::Rewind { .. }));
        let mut rewind = None;
        if rewound && let Some((_, draft)) = self.rewinding.take() {
            rewind = self.went_back(draft, recalled);
        }

        // Prompts that waited were given back: this client's, or any this
        // client asked to withdraw, are the person's to send again.
        let mut withdrawn_files = Vec::new();
        let told = match &event {
            Event::Record { record, .. } if in_order_record => match &**record {
                Record::Rewind { .. } => rewind,
                Record::Withdrawn { inputs } => {
                    let given = withdrawn_own(&self.mirror, inputs, client, &self.withdrawing);

                    given.map(|given| {
                        let restored = match given.text.is_empty() {
                            true => Restored::Unfit,
                            false => self.restore(given.text),
                        };
                        let had_files = !given.files.is_empty();
                        withdrawn_files = given.files;
                        let why = match given.manual {
                            true => "withdrawn",
                            false => "not sent, the turn did not end well",
                        };
                        let where_to = match (restored, had_files) {
                            (Restored::Alone, _) => ": back in the draft",
                            (Restored::After, _) => ": added after the draft",
                            (Restored::Unfit, true) => "",
                            (Restored::Unfit, false) => ": recall has it",
                        };

                        format!("{why}{where_to}")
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
        // What the owner says of the draft is the person's, not the
        // session's: it is taken here, before the mirror consumes the event.
        let drafted = match &event {
            Event::Draft {
                text,
                caret,
                revision,
                by,
            } => Some((text.clone(), *caret, *revision, by.clone())),
            _ => None,
        };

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

        let told = match drafted {
            Some((text, caret, revision, by)) => self.drafted(&text, caret, revision, &by, client),
            None => told,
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
            // What was refused is the person's again: the draft where there
            // is none, and after it where something is typed, so that no
            // word of theirs is ever taken away by a refusal.
            let restored = match sent.text.is_empty() {
                true => Restored::Unfit,
                false => self.restore(sent.text),
            };
            let where_to = match restored {
                Restored::Alone => "",
                Restored::After => ": added after the draft",
                Restored::Unfit => ": recall has it",
            };

            return Some((format!("not sent: {why}{where_to}"), sent.files));
        }
        if self.rewinding.take_if(|(asked, _)| *asked == tag).is_some() {
            return Some((format!("not done: {why}"), Vec::new()));
        }
        if self.warmed(tag) {
            return Some((why, Vec::new()));
        }

        None
    }

    /// The conversation stands where a rewind took it, and `text` is the
    /// prompt that stood there, or nothing. The one an earlier rewind gave
    /// back goes with the place it stood at, unless the person made it
    /// theirs. Something else that is written stays: a prompt recall holds
    /// is left there, and one it does not follows what is written. What the
    /// person is to read of it is returned.
    pub(super) fn went_back(
        &mut self,
        text: String,
        recalled: &dyn Fn(&str) -> bool,
    ) -> Option<String> {
        if self
            .given
            .take()
            .is_some_and(|given| given == self.composer.text())
        {
            self.composer.clear();
        }
        if text.is_empty() {
            return None;
        }
        if !self.composer.is_empty() && recalled(&text) {
            return Some("the prompt is in recall".into());
        }

        match self.restore(text.clone()) {
            Restored::Alone => {
                self.given = Some(text);
                None
            }
            Restored::After => Some("rewound: added after the draft".into()),
            Restored::Unfit => Some("the prompt is in recall".into()),
        }
    }

    /// Gives text that was never sent back to the draft: it becomes an empty
    /// one, and where something is already typed it follows a blank line, as
    /// one step of undo. What the two together cannot hold is the whole of it
    /// or none: text given back is never partly dropped.
    fn restore(&mut self, text: String) -> Restored {
        match self.composer.give(&text) {
            Ok(Given::Alone) => Restored::Alone,
            Ok(Given::After) => Restored::After,
            Err(_) => Restored::Unfit,
        }
    }

    /// Takes the session's draft as the owner told it, and what the person
    /// is to read of that: its own save says what the owner holds, and one of
    /// another connection's is taken only where nothing of this client's is
    /// unsaved.
    fn drafted(
        &mut self,
        text: &str,
        caret: usize,
        revision: u64,
        by: &str,
        client: &str,
    ) -> Option<String> {
        if by == client {
            // This client's own save, come back as the owner keeps it: what
            // it typed since is another save, and stays unsaved.
            self.draft.kept = text.to_owned();
            self.draft.revision = revision;
            self.draft.sent = None;
            self.draft.tries = 0;
            self.draft.tried.clear();
            if !self.unsaved() {
                self.draft.due = None;
            }
            return None;
        }

        // What another connection saved is taken only where this composer
        // still holds what this client last knew the owner had: nothing of
        // this client's is replaced under it, and a draft it went on from is
        // followed to where the other one took it.
        if self.unsaved() {
            return Some("draft also changed elsewhere".into());
        }

        // What the owner held is said nowhere in what it holds now: the text
        // that was here is in recall, because the owner does not drop what a
        // person typed to make room for what another one did.
        let replaced = !self.draft.kept.trim().is_empty() && !text.contains(&self.draft.kept);

        if self.composer.adopt(text.to_owned(), caret).is_ok() {
            self.draft.kept = text.to_owned();
            self.draft.revision = revision;
            if replaced {
                return Some("draft changed elsewhere; the previous one is in recall".to_owned());
            }
        } else {
            return Some("draft also changed elsewhere".into());
        }

        None
    }

    /// The owner holds a draft this save was not written from: nothing was
    /// replaced, and what was sent is the person's still.
    ///
    /// What the owner holds and what is typed here are put together by their
    /// text alone, so that no word of anyone's is dropped: a draft that says
    /// what this client typed is kept as it is, one this client's text is part
    /// of is taken whole, and two that say different things are joined, the
    /// owner's first, as one step of the draft's undo. Whichever it is, the
    /// save that follows is written from the revision the owner named.
    pub(super) fn conflicted(
        &mut self,
        text: &str,
        caret: usize,
        revision: u64,
        now_ms: u64,
    ) -> (Option<String>, Option<String>) {
        let held = text.to_owned();
        let mine = self.composer.text().to_owned();
        self.draft.revision = revision;
        self.draft.sent = None;
        self.draft.tries = 0;

        // The owner's is part of what is typed here, or says nothing: what is
        // typed stands, and is saved from the draft the owner named.
        if held.trim().is_empty() || mine.starts_with(&held) {
            // The same text on both sides is nothing to save: the revision it
            // was saved from is the owner's already.
            self.draft.due = (mine != held).then_some(now_ms);
            self.draft.kept = held;

            return (None, None);
        }

        // What is typed here is already in the owner's draft: there is
        // nothing of this client's to add, and the owner's is taken whole,
        // caret and all.
        if held.contains(&mine) {
            return match self.composer.adopt(held.clone(), caret) {
                Ok(()) => {
                    self.draft.kept = held;
                    self.draft.due = None;

                    (None, None)
                }
                Err(_) => {
                    self.draft.kept = String::new();

                    (
                        Some("draft changed elsewhere: too long to take, recall has it".to_owned()),
                        (!held.is_empty()).then_some(held),
                    )
                }
            };
        }

        // Neither says what the other does: both are kept, the owner's first,
        // a blank line between, with the caret where it was in what the
        // person typed.
        match self.composer.join(&held) {
            Ok(()) => {
                self.draft.kept = held;
                self.draft.due = Some(now_ms);

                (
                    Some("draft changed elsewhere: both are kept".to_owned()),
                    None,
                )
            }
            // The two together are more than a draft holds: the owner's is
            // the person's to take again from recall rather than be dropped
            // with nothing said.
            Err(_) => {
                self.draft.kept = String::new();
                self.draft.due = Some(now_ms);

                (
                    Some("draft changed elsewhere: too long to join, recall has it".to_owned()),
                    (!held.is_empty()).then_some(held),
                )
            }
        }
    }

    /// Whether what is typed here is not what the owner holds.
    fn unsaved(&self) -> bool {
        self.draft.kept != self.composer.text()
    }

    /// What is to be saved as the clock reads `now_ms`: nothing while what is
    /// typed is on disk, and nothing before it falls due, unless `now` is
    /// asked for — a view being left or a client parting has no later.
    pub(super) fn save_due(&mut self, now_ms: u64, now: bool) -> Option<Save> {
        // Nothing new to say: what is typed is the owner's, or it is on its
        // way there and has not been answered yet.
        if !self.unsaved() || self.draft.sent.as_deref() == Some(self.composer.text()) {
            self.draft.due = None;
            return None;
        }
        // A save refused as often as a client tries is not asked again for
        // the same words: what the person types next is a new save, and a
        // connection come back is a new try.
        if self.draft.tries >= super::TRIES && self.draft.tried == self.composer.text() {
            self.draft.due = None;
            return None;
        }
        if !now {
            let due = *self
                .draft
                .due
                .get_or_insert(now_ms.saturating_add(super::SAVE_MS));

            if now_ms < due {
                return None;
            }
        }

        let save = Save {
            caret: self.composer.caret(),
            from: self.draft.revision,
            text: self.composer.text().to_owned(),
        };

        // What the owner holds is what the echo of this save says: until it
        // comes, what was sent is not sent again, and a save the owner does
        // not keep is saved again when it says so.
        self.draft.due = None;
        self.draft.sent = Some(save.text.clone());

        Some(save)
    }

    /// The save falls due now: the view is left, or the client is going.
    pub(super) fn haste(&mut self) {
        self.draft.due = Some(0);
    }

    /// What was typed and not saved falls due at once: a connection came
    /// back, and it has a way to go now, as if it had never been refused.
    pub(super) fn resave(&mut self) {
        if self.unsaved() {
            self.draft.sent = None;
            self.draft.tried.clear();
            self.draft.tries = 0;
            self.haste();
        }
    }

    /// A save of this session's draft was not kept: what is typed goes again,
    /// further away each time, and is said to be here alone once the owner has
    /// refused it as many times as a client tries. What the person types next
    /// is a new save, and a connection come back is a new try.
    pub(super) fn unsaved_again(&mut self, now_ms: u64) -> Option<String> {
        let text = self.composer.text().to_owned();
        self.draft.sent = None;

        if self.draft.tried != text {
            self.draft.tried = text;
            self.draft.tries = 0;
        }
        self.draft.tries = self.draft.tries.saturating_add(1);

        match self.draft.tries {
            tries if tries < super::TRIES => {
                let backoff = super::BACKOFF_MS << (tries - 1);
                self.draft.due = Some(now_ms.saturating_add(backoff));

                None
            }
            _ => {
                self.draft.due = None;

                Some("draft not saved: the draft is kept only here".to_owned())
            }
        }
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
type Off = BTreeMap<Builtin, BTreeSet<String>>;

/// What the person turned off or on, between what `was` off and what is
/// `now`.
fn turned(was: &Off, now: &Off) -> Option<String> {
    let pairs = |off: &Off| -> BTreeSet<(&'static str, String)> {
        let pairs = off.iter().flat_map(|(tool, names)| {
            let named = names.iter();

            named.map(move |name| (tool.name(), name.clone()))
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
    use lh_client::{
        protocol::{Event, Glance, Runtime},
        record::{Accepted, Record},
    };
    use lh_core::record::InputOrigin;
    use lh_core::time::Wall;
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
            at_ms: Wall::from_millis(0),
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
