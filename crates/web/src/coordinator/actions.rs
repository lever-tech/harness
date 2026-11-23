//! What a page asks of the coordinator, and what follows only from it.
//!
//! Every action is a value the person made: a selection, a draft, a stop, an
//! answer, a page of history, a request to go on. What the coordinator sends
//! follows from the state it holds, never from what a page says the owner
//! should hear.

use super::{Connection, Coordinator, HOT_MIRRORS, HotMirror};
use crate::{action::ZoomMode, state::Refused};
use lh_core::{conversation::PROMPT_LIMIT, model::Effort, policy::Approval, record::Switch};
use lh_session::{
    protocol::{Launch, Loadable, Up, WireError},
    record::Seq,
    roster::{Attention, Brief},
};
use lh_view::{error_words, page::Zoom};

impl Coordinator {
    /// Follows `session`, or nothing.
    pub(super) fn select(&mut self, session: Option<String>) {
        if let Some(id) = &session
            && !self.briefs.contains_key(id)
        {
            self.notice = Some(format!("no session {}: the list is what there is", id));
            return;
        }
        self.show(session);
    }

    pub(super) fn show(&mut self, session: Option<String>) {
        if self.selected == session {
            return;
        }
        if let Some(old_id) = self.selected.clone() {
            self.previous_selected = Some(old_id);
        }
        if let Some(old) = self.current_mut() {
            old.tracked.forget_dwell();
        }
        self.stopping = false;
        self.loadable_explicit = false;
        self.selected = session;
        self.roster_dirty = true;
        self.blocks_dirty = true;

        if let Some(id) = self.selected.clone() {
            self.mirror_tick = self.mirror_tick.saturating_add(1);
            let tick = self.mirror_tick;
            let pool_bytes = self.pool_bytes;

            match self.mirrors.get_mut(&id) {
                Some(hot) => {
                    hot.last_used = tick;
                    hot.tracked.forget_dwell();
                }
                None => {
                    self.mirrors
                        .insert(id.clone(), HotMirror::new(id, tick, pool_bytes));
                }
            }

            self.evict_lru();
        }
    }

    /// Evicts the least-recently-used inactive mirror(s) when more than
    /// [`HOT_MIRRORS`] are held. A mirror holding an unresolved prompt is
    /// never evicted.
    fn evict_lru(&mut self) {
        while self.mirrors.len() > HOT_MIRRORS {
            let victim = self
                .mirrors
                .iter()
                .filter(|(id, hot)| {
                    self.selected.as_deref() != Some(id.as_str()) && hot.tracked.pending().is_none()
                })
                .min_by_key(|(_, hot)| hot.last_used)
                .map(|(id, _)| id.clone());

            let Some(victim) = victim else {
                break;
            };
            self.mirrors.remove(&victim);
            self.send(Up::Leave { session: victim });
        }
    }

    /// Which profiles a new session can be of.
    pub(super) fn profiles(&mut self) {
        if self.connection != Connection::Online {
            self.notice = Some("not read: there is no connection".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.profiles_tag = Some(self.tag);
        self.send(Up::Profiles { tag: self.tag });
    }

    /// A session of `profile`, in `directory` on the owner's machine: empty
    /// is the owner's home, and a path is a directory that is there.
    pub(super) fn create(&mut self, profile: String, directory: String) {
        if self.connection != Connection::Online {
            self.notice = Some("not made: there is no connection".into());
            return;
        }
        if self.creating.is_some() {
            self.notice = Some("a session is already being made".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.creating = Some(self.tag);
        self.send(Up::Create {
            tag: self.tag,
            profile,
            directory,
            shells: Vec::new(),
            auto: false,
        });
    }

    /// Sends a draft to the session on screen, attaching any `@MOUNT/PATH`
    /// mentions from the active profile's loadable files.
    pub(super) fn send_prompt(&mut self, session: &str, text: String) {
        if self.connection != Connection::Online || !self.ready() {
            self.notice = Some("not sent: the session is not connected".into());
            return;
        }
        if self.selected.as_deref() != Some(session) {
            self.notice = Some("not sent: that is not the session on screen".into());
            return;
        }
        if text.trim().is_empty() {
            self.notice = Some("not sent: nothing was written".into());
            return;
        }
        if text.len() > PROMPT_LIMIT {
            self.notice = Some("not sent: it is longer than a prompt may be".into());
            return;
        }
        if self.pending().is_some() {
            self.notice = Some("not sent: a prompt of this page is unresolved".into());
            return;
        }

        let Some(hot) = self.mirrors.get_mut(session) else {
            return;
        };
        let session_profile = &hot.tracked.mirror().glance.profile;
        let load = if self.loadable_profile.as_deref() == Some(session_profile.as_str()) {
            Loadable::mentioned(&text, &self.loadable)
        } else {
            Vec::new()
        };
        self.tag = self.tag.saturating_add(1);
        self.key = self.key.saturating_add(1);
        let (tag, key, generation) = (self.tag, self.key, self.generation);
        let up = hot.tracked.send_prompt(tag, key, text, load, generation);
        self.send(up);
        self.submitted = true;
    }

    /// Sends the unresolved prompt again, under the key it already has.
    pub(super) fn retry(&mut self) {
        if !self.ready() {
            self.notice = Some("not sent: the session is not connected".into());
            return;
        }
        let Some((pending_session, _)) = self.pending() else {
            self.notice = Some("nothing is unresolved".into());
            return;
        };
        let pending_session = pending_session.to_owned();
        if self.selected.as_deref() != Some(pending_session.as_str()) {
            self.notice = Some("not sent: that prompt is of a session not on screen".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        let (tag, generation) = (self.tag, self.generation);
        let Some(hot) = self.mirrors.get_mut(&pending_session) else {
            return;
        };
        if let Some(up) = hot.tracked.retry_prompt(tag, generation) {
            self.send(up);
        }
    }

    /// Stops the turn of the session on screen, if the control is the one
    /// showing now.
    pub(super) fn stop(&mut self, session: &str, token: &str) {
        if self.selected.as_deref() != Some(session) || self.connection != Connection::Online {
            self.notice = Some("that stop is out of date".into());
            return;
        }
        if self.stop_token().as_deref() != Some(token) {
            self.notice = Some("that stop is out of date".into());
            return;
        }
        self.send(Up::Stop {
            session: session.to_owned(),
        });
        self.stopping = true;
    }

    /// Answers the call the owner asks about, if the control is the one
    /// showing now. Nothing else gives consent.
    pub(super) fn answer(&mut self, session: &str, token: &str, allow: bool, note: Option<String>) {
        let Some(asking) = self.asking() else {
            self.notice = Some("there is no question to answer".into());
            return;
        };
        if self.selected.as_deref() != Some(session) || asking.out.token != token {
            self.notice = Some("that approval is out of date: read it again".into());
            return;
        }
        let approval = if allow {
            Approval::AllowOnce
        } else {
            Approval::Deny
        };
        let note = (!allow)
            .then_some(note)
            .flatten()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());

        if note.as_ref().is_some_and(|text| text.len() > PROMPT_LIMIT) {
            self.notice = Some("not sent: the note is longer than a prompt may be".into());
            return;
        }

        self.send(Up::Answer {
            session: session.to_owned(),
            call: asking.wire.clone(),
            approval,
            note,
        });
        if let Some(hot) = self.mirrors.get_mut(session) {
            hot.tracked.mark_answered(asking.wire);
        }
        self.stopping = false;
    }

    /// Asks the session to go on with the turn that failed or was stopped,
    /// with no new prompt, if the control is the one showing now.
    pub(super) fn continue_turn(&mut self, session: &str, token: &str) {
        if self.selected.as_deref() != Some(session)
            || self.continue_token().as_deref() != Some(token)
        {
            self.notice = Some("that continue is out of date".into());
            return;
        }

        self.tag = self.tag.saturating_add(1);
        self.send(Up::Continue {
            tag: self.tag,
            session: session.to_owned(),
        });
    }

    /// Reads records before the window shown.
    pub(super) fn earlier(&mut self, session: &str) {
        if self.selected.as_deref() != Some(session) {
            self.notice = Some("that page is not on screen".into());
            return;
        }
        if !self.ready() {
            self.notice = Some("not read: there is no connection".into());
            return;
        }
        if !self.older() {
            self.notice = Some("the session begins here".into());
            return;
        }
        let Some(hot) = self.mirrors.get_mut(session) else {
            return;
        };
        if hot.tracked.reading().is_some() {
            return;
        }
        if hot.projection_cut || !hot.tracked.earlier_fits() {
            self.notice = Some("earlier history is outside this window's limit".into());
            return;
        }
        // One page of reading is one operation: the pages of the last are
        // not this one's bound.
        hot.tracked.reset_pages();
        hot.further = true;
    }

    /// Changes the conversation zoom level.
    pub(super) fn set_zoom(&mut self, mode: ZoomMode) {
        let next = match mode {
            ZoomMode::Next => self.zoom.next(),
            ZoomMode::Story => Zoom::Story,
            ZoomMode::Steps => Zoom::Steps,
            ZoomMode::All => Zoom::All,
            ZoomMode::More => self.zoom.step(true),
            ZoomMode::Less => self.zoom.step(false),
        };
        if next != self.zoom {
            self.zoom = next;
            self.blocks_dirty = true;
        }
        self.notice = Some(format!(
            "zoom: {} ({})",
            self.zoom.name(),
            self.zoom.about()
        ));
    }

    /// Switches to the next (or previous) session that needs attention.
    pub(super) fn next_waiting(&mut self, back: bool) {
        let mut needing: Vec<&Brief> = self
            .briefs
            .values()
            .filter(|brief| brief.attention() < Attention::Running)
            .collect();
        needing.sort_by(|a, b| a.rank().cmp(&b.rank()).then_with(|| a.id.cmp(&b.id)));

        let count = needing.len();
        let here = self
            .selected
            .as_deref()
            .and_then(|sel| needing.iter().position(|brief| brief.id == sel));

        if count == usize::from(here.is_some()) {
            self.notice = Some("no other session needs you".into());
            return;
        }

        let to = match (back, here) {
            (false, Some(at)) => (at + 1) % count,
            (true, Some(at)) => (at + count - 1) % count,
            (false, None) => 0,
            (true, None) => count - 1,
        };
        let session = needing[to].id.clone();
        self.show(Some(session));
    }

    /// Switches back to the session shown before this one.
    pub(super) fn before(&mut self) {
        let Some(prev) = self.previous_selected.clone() else {
            self.notice = Some("no other session was shown yet".into());
            return;
        };
        if !self.briefs.contains_key(&prev) {
            self.previous_selected = None;
            self.notice = Some("the previous session is no longer listed".into());
            return;
        }
        self.show(Some(prev));
    }

    /// Changes settings for `session` (rename, effort, profile, shell, switch).
    pub(super) fn set_settings(
        &mut self,
        session: &str,
        name: Option<String>,
        effort: Option<Effort>,
        profile: Option<String>,
        shell: Option<Launch>,
        switch: Option<Switch>,
    ) {
        if self.connection != Connection::Online {
            self.notice = Some("not updated: there is no connection".into());
            return;
        }
        if name.is_none()
            && effort.is_none()
            && profile.is_none()
            && shell.is_none()
            && switch.is_none()
        {
            self.notice = Some("nothing to change".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.send(Up::Set {
            tag: self.tag,
            session: session.to_owned(),
            name,
            effort,
            profile,
            shell,
            switch,
        });
    }

    /// Summarizes the context of `session` now.
    pub(super) fn compact(&mut self, session: &str, focus: Option<String>) {
        if self.connection != Connection::Online {
            self.notice = Some("not compacted: there is no connection".into());
            return;
        }
        let focus = focus
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty());
        if focus.as_ref().is_some_and(|text| text.len() > PROMPT_LIMIT) {
            self.notice = Some("not compacted: the focus is longer than a prompt may be".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.send(Up::Compact {
            tag: self.tag,
            session: session.to_owned(),
            focus,
        });
    }

    /// Rewinds `session` back to record `to`.
    pub(super) fn rewind(&mut self, session: &str, to: &str) {
        if self.connection != Connection::Online {
            self.notice = Some("not rewound: there is no connection".into());
            return;
        }
        let Ok(seq) = to.trim().parse::<Seq>() else {
            self.notice = Some("not rewound: that is not a record number".into());
            return;
        };
        self.tag = self.tag.saturating_add(1);
        self.send(Up::Rewind {
            tag: self.tag,
            session: session.to_owned(),
            to: seq,
        });
    }

    /// Forks `session` beside itself.
    pub(super) fn fork(&mut self, session: &str) {
        if self.connection != Connection::Online {
            self.notice = Some("not forked: there is no connection".into());
            return;
        }
        if self.creating.is_some() {
            self.notice = Some("a session is already being made".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.creating = Some(self.tag);
        self.send(Up::Fork {
            tag: self.tag,
            session: session.to_owned(),
        });
    }

    /// Archives `session` out of the list.
    pub(super) fn archive(&mut self, session: &str) {
        if self.connection != Connection::Online {
            self.notice = Some("not archived: there is no connection".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.send(Up::Archive {
            tag: self.tag,
            session: session.to_owned(),
        });
    }

    /// Deletes `session` and its files.
    pub(super) fn delete(&mut self, session: &str) {
        if self.connection != Connection::Online {
            self.notice = Some("not deleted: there is no connection".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.send(Up::Delete {
            tag: self.tag,
            session: session.to_owned(),
        });
    }

    /// Warms the provider's cache for `session`.
    pub(super) fn warm(&mut self, session: &str) {
        if self.connection != Connection::Online {
            self.notice = Some("not warmed: there is no connection".into());
            return;
        }
        if self.warming_tag.is_some() {
            self.notice = Some("already warming".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.warming_tag = Some(self.tag);
        self.send(Up::Warm {
            tag: self.tag,
            session: session.to_owned(),
        });
    }

    /// Takes queued prompts back into the draft.
    pub(super) fn withdraw(&mut self, session: &str, inputs: Vec<String>) {
        if self.connection != Connection::Online {
            self.notice = Some("not withdrawn: there is no connection".into());
            return;
        }
        let ids: Vec<u64> = if inputs.is_empty() {
            let Some(hot) = self.mirrors.get(session) else {
                self.notice = Some("there is no queued prompt to withdraw".into());
                return;
            };
            let Some(last) = hot.tracked.mirror().glance.queue.last() else {
                self.notice = Some("there is no queued prompt to withdraw".into());
                return;
            };
            vec![last.id]
        } else {
            let mut parsed = Vec::with_capacity(inputs.len());
            for item in &inputs {
                let Ok(id) = item.parse::<u64>() else {
                    self.notice = Some("not withdrawn: invalid queued prompt id".into());
                    return;
                };
                parsed.push(id);
            }
            parsed
        };

        if let Some(hot) = self.mirrors.get_mut(session) {
            hot.withdrawing.extend(ids.iter().copied());
        }
        self.send(Up::Withdraw {
            session: session.to_owned(),
            inputs: ids,
        });
    }

    /// Asks the owner for loadable files for `profile` (or the selected
    /// session's profile when absent).
    pub(super) fn request_loadable(&mut self, profile: Option<String>) {
        if self.connection != Connection::Online {
            self.notice = Some("not read: there is no connection".into());
            return;
        }
        let explicit = profile.is_some();
        let profile = profile.unwrap_or_else(|| self.current_mirror().glance.profile.clone());
        if profile.is_empty() {
            self.notice = Some("not read: no session is open".into());
            return;
        }
        if self.loadable_profile.as_deref() != Some(profile.as_str()) {
            self.loadable.clear();
            self.loadable_dirty = true;
        }
        self.loadable_profile = Some(profile.clone());
        self.loadable_explicit = explicit;
        self.tag = self.tag.saturating_add(1);
        self.loadable_tag = Some(self.tag);
        self.send(Up::Loadable {
            tag: self.tag,
            profile,
        });
    }

    /// Asks the owner for recently written prompts across sessions.
    pub(super) fn request_recall(&mut self) {
        if self.connection != Connection::Online {
            self.notice = Some("not read: there is no connection".into());
            return;
        }
        self.tag = self.tag.saturating_add(1);
        self.recall_tag = Some(self.tag);
        self.send(Up::Recall { tag: self.tag });
    }

    /// What the page says is in sight, on its own clock.
    pub(super) fn sight(&mut self, session: Option<String>, seq: Option<String>, now_ms: u64) {
        let ready = self.ready();
        let selected = self.selected.clone();
        let Some(selected) = selected else {
            return;
        };
        let eligible = match (session, seq) {
            (Some(session), Some(seq)) if session == selected => seq.parse::<Seq>().ok(),
            _ => None,
        };

        let up = {
            let Some(hot) = self.mirrors.get_mut(&selected) else {
                return;
            };
            let eligible = eligible.filter(|seq| {
                hot.visible_end == Some(*seq) && hot.tracked.seen() != Some(*seq) && ready
            });
            hot.tracked.sample_seen(eligible, now_ms)
        };

        if let Some(up) = up {
            self.send(up);
        }
    }

    /// The session did not take a prompt this page sent: the person has it
    /// again, and it is theirs to send as a new one.
    pub(super) fn refused_prompt(&mut self, tag: u64, error: &WireError) -> bool {
        let refused = self
            .mirrors
            .values_mut()
            .find_map(|hot| {
                let pending = hot.tracked.settle_failed(tag)?;
                Some((hot.tracked.session().to_owned(), pending.text))
            })
            .or_else(|| {
                let (session, pending) = self.stranded.take_if(|(_, p)| p.tag == tag)?;
                Some((session, pending.text))
            });

        let Some((session, text)) = refused else {
            return false;
        };

        self.notice = Some(format!("not sent: {}", error_words(error)));
        self.refused = Some(Refused { session, text });
        true
    }
}
