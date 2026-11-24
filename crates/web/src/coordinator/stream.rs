//! The owner's side: its lines, the hot session windows they fill, and the
//! reads that keep the shown window whole.
//!
//! Nothing of the owner's is applied outside a connection this page opened.
//! Hot mirrors in the LRU stay up to date in the background so switching
//! between recent sessions is instant; only the shown session drives
//! pagination and DOM block transitions.

use super::{Connection, Coordinator, Hello, RECALL_MOST};
use crate::{blocks::name, state::Withdrawn};
use lh_session::{
    client::{EventOutcome, PageOutcome, WantStep},
    protocol::{Down, Event, Loadable, Up},
    record::{Record, Seq},
};
use lh_view::{page, roster::label, withdrawn_own};
use std::sync::Arc;

impl Coordinator {
    /// Takes one line of the owner's.
    pub(super) fn receive(&mut self, down: Down, wire_bytes: usize) -> Vec<u8> {
        self.submitted = false;

        // Nothing of the owner's is applied outside a connection this page
        // opened: the tail of a stream that went is not news.
        if !self.connected {
            return self.encode(Vec::new());
        }

        if self.hello != Hello::Spoken && !matches!(down, Down::Hello { .. }) {
            return self.encode(Vec::new());
        }
        let mut recorded = Vec::new();
        match down {
            Down::Hello { version } => self.on_hello(version),
            Down::Briefs { briefs } => self.on_briefs(briefs),
            Down::Gone { sessions } => self.on_gone(sessions, "was put away"),
            Down::Deleted { sessions } => self.on_gone(sessions, "was deleted"),
            Down::Created { tag, session } => self.on_created(tag, session),
            Down::Profiles { tag, profiles } => {
                if self.profiles_tag == Some(tag) {
                    self.profiles_tag = None;
                    self.profiles = profiles;
                    self.profiles_dirty = true;
                }
                if let Some((_, command)) = self.asking.take_if(|(asked, _)| *asked == tag) {
                    let choices = self.profiles.iter().map(|p| (p.clone(), p.clone()));
                    self.ask(command, Some(String::new()), choices.collect());
                }
            }
            Down::Loadable { tag, files } => {
                if self.loadable_tag == Some(tag) {
                    self.loadable_tag = None;
                    self.loadable = files.into_iter().filter(Loadable::spelled).collect();
                }
            }
            Down::Recall { tag, mut prompts } => {
                if let Some((_, command)) = self.asking.take_if(|(asked, _)| *asked == tag) {
                    prompts.truncate(RECALL_MOST);
                    let choices = prompts.into_iter().map(|text| (text.clone(), text));
                    self.ask(command, None, choices.collect());
                }
            }
            Down::Done { tag } => self.on_replied(tag, None),
            Down::Failed { tag, error } => self.on_replied(tag, Some(error)),
            Down::Event { session, event } => {
                recorded = self.on_event(session, event, wire_bytes);
            }
            Down::Page {
                tag,
                session,
                from,
                records,
            } => self.on_page(tag, session, from, records, wire_bytes),
        }
        self.flow();
        self.encode(recorded)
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

        if !hot.tracked.has_head() && !matches!(&event, Event::Head { .. }) {
            return Vec::new();
        }

        // Recover queued prompts of this client (or explicitly withdrawn by
        // this page) before `apply_event` removes them from `glance.queue`.
        let mut withdrawn = None;
        let mut withdrawn_notice = None;
        let mut settled_withdrawing: Vec<u64> = Vec::new();
        if let Event::Record { seq, record } = &event
            && *seq == hot.tracked.mirror().history().next()
        {
            match &**record {
                Record::Withdrawn { inputs } => {
                    settled_withdrawing.extend(inputs.iter().copied());
                    if let Some(client) = client
                        && let Some(text) = withdrawn_own(
                            &hot.tracked.mirror().glance.queue,
                            inputs,
                            client,
                            &hot.withdrawing,
                        )
                    {
                        let manual = inputs.iter().any(|id| hot.withdrawing.contains(id))
                            || hot.tracked.mirror().status.is_some();
                        withdrawn = Some(Withdrawn {
                            session: session.clone(),
                            text,
                        });
                        withdrawn_notice = Some(if manual {
                            "withdrawn: back in the draft"
                        } else {
                            "not sent, the turn did not end well: back in the draft"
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

        let recorded = if is_selected {
            page::recorded(hot.tracked.mirror(), &event)
        } else {
            Vec::new()
        };

        let outcome = hot.tracked.apply_event(event, client, 0, Some(wire_bytes));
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

        if let Some(withdrawn) = withdrawn {
            self.withdrawn = Some(withdrawn);
        }
        if let Some(notice) = withdrawn_notice {
            self.notice = Some(if is_selected {
                notice.into()
            } else {
                format!("{}: {notice}", label(&self.briefs, &session))
            });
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

        match hot
            .tracked
            .apply_page(tag, from, records, client, Some(wire_bytes))
        {
            PageOutcome::Unmatched => return,
            PageOutcome::Applied { .. } => {
                if is_selected {
                    self.blocks_dirty = true;
                }
            }
            PageOutcome::Disjoint => {
                if is_selected {
                    self.notice = Some("an earlier page did not join the history".into());
                }
                return;
            }
            PageOutcome::Oversize => {
                if is_selected {
                    self.notice = Some("earlier history is larger than this window".into());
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
        let Some(session) = self.selected.clone() else {
            return;
        };
        let generation = self.generation;
        let mut tag = self.tag;
        let mut out = Vec::new();
        let mut capped_notice = false;
        let mut want_loadable: Option<String> = None;

        if let Some(hot) = self.mirrors.get_mut(&session) {
            if !hot.tracked.has_head() {
                if let WantStep::Send(up) = hot.tracked.next_request(&mut tag, false) {
                    out.push(up);
                }
            } else {
                if let Some(up) = hot.tracked.replay_pending(&mut tag, generation) {
                    out.push(up);
                }

                let more = std::mem::take(&mut hot.further);
                match hot.tracked.next_request(&mut tag, more) {
                    WantStep::Send(up) => out.push(up),
                    WantStep::Capped if more => capped_notice = true,
                    WantStep::Capped | WantStep::Idle => {}
                }

                let profile = &hot.tracked.mirror().glance.profile;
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
            out.push(Up::Loadable { tag, profile });
        }

        self.tag = tag;
        for up in out {
            self.send(up);
        }
        if capped_notice {
            self.notice = Some("earlier records are more than this window holds".into());
        }
    }
}
