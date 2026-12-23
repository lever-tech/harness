//! The owner's side: its lines, the hot session windows they fill, and the
//! reads that keep the shown window whole.
//!
//! Nothing of the owner's is applied outside a connection this page opened.
//! Hot mirrors in the LRU stay up to date in the background so switching
//! between recent sessions is instant; only the shown session drives
//! pagination and DOM block transitions.

use super::{Connection, Coordinator, Hello, actions::page_at, commands::GOING_BACK};
use crate::state::Answer;
use crate::{
    blocks::name,
    state::{ConflictOut, DraftOut, Returned},
};
use lh_client::{
    mirror::{EventOutcome, PageOutcome, WantStep},
    protocol::{Down, Event, Loadable, Up},
    record::{Record, Seq},
};
use lh_core::tool::Builtin;
use lh_view::{page, roster::label, withdrawn_own};
use std::sync::Arc;

impl Coordinator {
    /// Takes one line of the owner's.
    pub(super) fn receive(&mut self, down: Down, wire_bytes: usize) -> Answer {
        self.submitted = false;

        // Nothing of the owner's is applied outside a connection this page
        // opened: the tail of a stream that went is not news.
        if !self.connected {
            return self.answered(Vec::new());
        }

        if self.hello != Hello::Spoken && !matches!(down, Down::Hello { .. }) {
            return self.answered(Vec::new());
        }
        let mut recorded = Vec::new();
        match down {
            Down::Hello { version, .. } => self.on_hello(version),
            Down::Briefs { briefs } => self.on_briefs(briefs),
            Down::Asked { session, asked } => self.approvals.set(session, asked),
            Down::Deleted { sessions } => self.on_deleted(sessions),
            Down::Created { tag, session } => self.on_created(tag, session),
            Down::Profiles { tag, profiles } => {
                if let Some((_, command)) = self.asking.take_if(|(asked, _)| *asked == tag) {
                    let mirror = self.current_mirror();
                    let now = mirror.glance.profile.as_str();
                    let pending = mirror
                        .runtime
                        .pending
                        .profile
                        .as_deref()
                        .filter(|&next| !next.is_empty() && next != now);
                    let choices = profiles.iter().map(|offer| {
                        let p = &offer.name;
                        let label = if !now.is_empty() && p == now {
                            format!("{p} · now")
                        } else if pending == Some(p.as_str()) {
                            format!("{p} · next")
                        } else {
                            p.clone()
                        };
                        (label, p.clone())
                    });
                    self.ask(command, Some(String::new()), choices.collect());
                }
                if self.profiles_tag == Some(tag) {
                    self.profiles_tag = None;
                    self.profiles = profiles;
                    self.profiles_dirty = true;
                }
            }
            Down::Loadable { tag, files } => {
                if self.loadable_tag == Some(tag) {
                    self.loadable_tag = None;
                    self.loadable = files.into_iter().filter(Loadable::spelled).collect();
                    self.loadable_dirty = true;
                }
            }
            Down::Recall { tag, prompts } => {
                if let Some((_, command)) = self.asking.take_if(|(asked, _)| *asked == tag) {
                    self.recalled(command, prompts);
                }
            }
            Down::Done { tag } => self.on_replied(tag, None),
            Down::Failed { tag, error } => self.on_replied(tag, Some(error)),
            Down::DraftConflict {
                session,
                text,
                caret,
                revision,
            } => {
                self.drafting.remove(&session);
                let at = page_at(&text, caret);
                self.conflicts.insert(
                    session.clone(),
                    ConflictOut {
                        session,
                        text,
                        caret: at,
                        revision,
                    },
                );
            }
            Down::Event { session, event } => {
                recorded = self.on_event(session, event, wire_bytes);
            }
            Down::Page {
                tag,
                session,
                from,
                records,
            } => self.on_page(tag, session, from, records, wire_bytes),
            Down::Uploaded { tag, session, file } => self.on_uploaded(tag, session, file),

            Down::Context { .. } => {}
            Down::Models { tag, models } => {
                if let Some((_, command)) = self.asking.take_if(|(asked, _)| *asked == tag) {
                    // The profile's own is the first choice: the empty name
                    // takes the model away.
                    let agent = command.action == lh_view::command::Action::Switch(Builtin::Agent);
                    let own = (
                        "profile's own".to_owned(),
                        if agent {
                            "model ".to_owned()
                        } else {
                            String::new()
                        },
                    );
                    let names = models.into_iter().map(|name| {
                        let value = if agent {
                            format!("model {name}")
                        } else {
                            name.clone()
                        };
                        (name, value)
                    });
                    self.ask(
                        command,
                        Some(String::new()),
                        std::iter::once(own).chain(names).collect(),
                    );
                }
            }
        }
        self.flow();
        self.answered(recorded)
    }

    /// Takes what happened in a hot session. Background hot mirrors stay in
    /// sync (and recover withdrawn prompts or settle pending ones); only the
    /// shown session emits DOM block transition pairs.
    fn on_event(
        &mut self,
        session: String,
        event: Event,
        wire_bytes: usize,
    ) -> Vec<(String, String)> {
        let is_selected = self.selected.as_deref() == Some(session.as_str());
        let client = self.client.as_deref();
        let Some(hot) = self.mirrors.get_mut(&session) else {
            return Vec::new();
        };

        // Recover queued prompts of this client (or explicitly withdrawn by
        // this page) before `apply` removes them from `glance.queue`.
        let mut returned = None;
        let mut withdrawn_notice = None;
        let mut settled_withdrawing: Vec<u64> = Vec::new();
        if let Event::Record { seq, record } = &event
            && *seq == hot.mirror.history().next()
        {
            match &**record {
                Record::Withdrawn { inputs } => {
                    settled_withdrawing.extend(inputs.iter().copied());
                    if let Some(client) = client
                        && let Some(given) =
                            withdrawn_own(&hot.mirror, inputs, client, &hot.withdrawing)
                    {
                        if !given.files.is_empty() {
                            self.tray.restore_media(&session, &given.files);
                        }
                        if !given.text.is_empty() {
                            returned = Some(Returned {
                                session: session.clone(),
                                text: given.text,
                                why: match given.manual {
                                    true => "withdrawn",
                                    false => "not sent",
                                },
                                recalled: None,
                            });
                        }
                        withdrawn_notice = Some(match given.manual {
                            true => "withdrawn: back in the draft",
                            false => "not sent, the turn did not end well: back in the draft",
                        });
                    }
                }
                Record::Message {
                    input: Some(taken), ..
                } => {
                    settled_withdrawing.push(*taken);
                }
                _ => {}
            }
        }

        // A prompt this page asked to go back to before leaves the
        // transcript with the rewind, and is the person's to send again: it
        // is given back the moment the session went back, not before.
        let went_back = match &event {
            Event::Record { record, .. } => match **record {
                Record::Rewind { to } => Some(to),
                _ => None,
            },
            Event::Head { catchup, .. } => catchup.iter().find_map(|record| match **record {
                Record::Rewind { to } => Some(to),
                _ => None,
            }),
            _ => None,
        };
        if let Some(to) = went_back
            && self
                .rewinding
                .as_ref()
                .is_some_and(|(_, asked, at, _)| asked == &session && *at == to)
            && let Some((_, _, _, text)) = self.rewinding.take()
        {
            // What the page said of the jump is the log's to say now.
            if self.notice.as_ref().map(|notice| notice.text.as_str()) == Some(GOING_BACK) {
                self.notice = None;
            }
            // A jump before a call leaves the draft alone: what it puts in the
            // person's hands is a prompt's, and a call's is nothing.
            if !text.is_empty() {
                let recalled = self.recall.iter().any(|held| held.text == text);
                returned = Some(Returned {
                    session: session.clone(),
                    text,
                    why: "rewound",
                    recalled: Some(recalled),
                });
            }
        }

        let recorded = if is_selected {
            page::recorded(&hot.mirror, &event)
        } else {
            Vec::new()
        };

        // The draft the owner holds, told to the page for the session it
        // shows: another connection's is taken only where nothing of this
        // page's is unsaved, and this page's own is the answer to a save,
        // which is no draft to take.
        if let Event::Draft {
            text,
            caret,
            revision,
            by,
        } = &event
        {
            let own = Some(by.as_str()) == client;
            if own {
                self.drafting.remove(&session);
            }

            // This page's own save is answered wherever the page looks: what
            // the owner holds of it is the page's bookkeeping, not its
            // screen. Another connection's is no news of a session not shown.
            if own || is_selected {
                self.drafts.insert(
                    session.clone(),
                    DraftOut {
                        session: session.clone(),
                        text: text.clone(),
                        caret: page_at(text, *caret),
                        revision: *revision,
                        own,
                    },
                );
            }
        }

        // The page keeps no status clock: `now_ms` is 0.
        let had_pending = hot.mirror.pending().is_some();
        let outcome = hot.mirror.apply(event, client, 0, wire_bytes);
        if had_pending && hot.mirror.pending().is_none() {
            self.tray.settle_prompt(&session);
        }
        match outcome {
            EventOutcome::Ignored => return Vec::new(),
            EventOutcome::Gap => {
                hot.withdrawing.clear();
                if is_selected {
                    self.blocks_dirty = true;
                }
                return Vec::new();
            }
            EventOutcome::Applied { joined } => {
                for id in settled_withdrawing {
                    hot.withdrawing.remove(&id);
                }
                if joined == Some(false) {
                    hot.visible_end = None;
                    hot.visible_end_id = None;
                    hot.withdrawing.clear();
                }
                if joined.is_some() {
                    hot.further = false;
                }
                if is_selected {
                    self.blocks_dirty = true;
                }
            }
        }

        if let Some(returned) = returned {
            self.returned = Some(returned);
        }
        if let Some(notice) = withdrawn_notice {
            // What became of the prompt is what happened to it, whichever way
            // it went back: the terminal says both of these as it says what
            // did happen.
            let said = if is_selected {
                notice.to_owned()
            } else {
                format!("{}: {notice}", label(&self.briefs, &session))
            };

            self.tell(said);
        }

        self.enforce_pool_budget();

        recorded
            .into_iter()
            .map(|(from, to)| (name(&from), name(&to)))
            .collect()
    }

    /// Takes the records asked for with `tag` for any hot session that
    /// requested them.
    fn on_page(
        &mut self,
        tag: u64,
        session: String,
        from: Seq,
        records: Vec<Arc<Record>>,
        wire_bytes: usize,
    ) {
        let is_selected = self.selected.as_deref() == Some(session.as_str());
        let client = self.client.as_deref();
        let Some(hot) = self.mirrors.get_mut(&session) else {
            return;
        };

        match hot.mirror.page(tag, from, records, client, wire_bytes) {
            PageOutcome::Unmatched => return,
            PageOutcome::Applied { .. } => {
                if is_selected {
                    self.blocks_dirty = true;
                }
            }
            PageOutcome::Disjoint => {
                if is_selected {
                    self.tell_problem("an earlier page did not join the history");
                }
                return;
            }
            PageOutcome::Oversize => {
                if is_selected {
                    self.tell_problem("earlier history is larger than this window");
                }
                return;
            }
        }

        self.enforce_pool_budget();
    }

    /// Asks the owner for what the shown window lacks: its head, a pending
    /// prompt replay, records before it, or loadable files for its profile.
    pub(super) fn flow(&mut self) {
        if self.connection != Connection::Online {
            return;
        }
        // The profiles are read once on each connection without being asked
        // for: a page's composer offers them, and its reply asks nothing.
        if self.profiles_tag.is_none() && self.profiles_for != Some(self.generation) {
            self.profiles();
        }
        let Some(session) = self.selected.clone() else {
            // Nothing is shown: no profile's files are this page's to offer.
            if self.loadable_profile.take().is_some() || !self.loadable.is_empty() {
                self.loadable.clear();
                self.loadable_dirty = true;
            }

            return;
        };
        let generation = self.generation;
        let mut tag = self.tag;
        let mut out = Vec::new();
        let mut capped_notice = false;
        let mut want_loadable: Option<String> = None;

        if let Some(hot) = self.mirrors.get_mut(&session) {
            if hot.mirror.head().is_none() {
                if let WantStep::Send(up) = hot.mirror.want(&mut tag, false) {
                    out.push(up);
                }
            } else {
                if let Some(up) = hot.mirror.replay_pending(&mut tag, generation) {
                    out.push(up);
                }

                let more = std::mem::take(&mut hot.further);
                match hot.mirror.want(&mut tag, more) {
                    WantStep::Send(up) => out.push(up),
                    WantStep::Capped if more => capped_notice = true,
                    WantStep::Capped | WantStep::Idle => {}
                }

                let profile = &hot.mirror.glance.profile;
                if !profile.is_empty()
                    && self.loadable_profile.as_deref() != Some(profile.as_str())
                    && self.loadable_tag.is_none()
                {
                    want_loadable = Some(profile.clone());
                }
            }
        }

        if let Some(profile) = want_loadable {
            tag = tag.saturating_add(1);
            self.loadable_profile = Some(profile.clone());
            self.loadable_tag = Some(tag);
            self.loadable.clear();
            self.loadable_dirty = true;
            out.push(Up::Loadable { tag, profile });
        }

        self.tag = tag;
        for up in out {
            self.send(up);
        }
        if capped_notice {
            self.tell_problem("earlier records are more than this window holds");
        }
    }
}
