//! What a page asks of the coordinator, and what follows only from it.
//!
//! Every action is a value the person made: a selection, a draft, a stop, an
//! answer, a page of history, a request to go on. What the coordinator sends
//! follows from the state it holds, never from what a page says the owner
//! should hear.

use super::{Connection, Coordinator, HOT_MIRRORS, HotMirror};
use crate::{
    action::{ReviewWay, Rings},
    blocks,
    state::Refused,
};
use lh_client::{
    history::Part,
    protocol::{Loadable, Up, WireError},
    record::Seq,
};
use lh_core::{conversation::PROMPT_LIMIT, policy::Approval};
use lh_front::notify::{Need, Notify};
use lh_view::{
    ask::{Here, Said, point_at},
    error_words,
    roster::label,
};

impl Coordinator {
    /// Follows `session`, or nothing.
    pub(super) fn select(&mut self, session: Option<String>) {
        if let Some(id) = &session
            && !self.briefs.contains_key(id)
        {
            self.tell_problem(format!("no session {}: the list is what there is", id));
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
            old.mirror.forget_dwell();
        }
        self.stopping = false;
        self.asking = None;
        self.review_focus = None;
        self.selected = session;
        self.roster_dirty = true;
        self.blocks_dirty = true;
        self.loadable_dirty = true;

        if let Some(id) = self.selected.clone() {
            self.mirror_tick = self.mirror_tick.saturating_add(1);
            let tick = self.mirror_tick;
            let pool_bytes = self.pool_bytes;

            match self.mirrors.get_mut(&id) {
                Some(hot) => {
                    hot.last_used = tick;
                    hot.mirror.forget_dwell();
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
                    self.selected.as_deref() != Some(id.as_str()) && hot.mirror.pending().is_none()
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

    /// Sends what `up` makes under the next tag, where there is a
    /// connection to send it on; `not` words what was not done.
    pub(super) fn tagged(&mut self, not: &str, up: impl FnOnce(u64) -> Up) -> Option<u64> {
        if self.connection != Connection::Online {
            self.say_so(Said::offline(not));
            return None;
        }
        self.tag = self.tag.saturating_add(1);
        self.send(up(self.tag));

        Some(self.tag)
    }

    /// Sends what a command on the session shown came to under the next tag,
    /// or says why it does not go. The tag is answered where it went.
    pub(super) fn ask_of(
        &mut self,
        ask: impl FnOnce(Here<'_>, u64) -> Result<(Up, Option<Said>), Said>,
    ) -> Option<u64> {
        let tag = self.tag.saturating_add(1);

        match ask(self.here(), tag) {
            Ok((up, said)) => {
                self.tag = tag;
                self.send(up);
                if let Some(said) = said {
                    self.say_so(said);
                }
                Some(tag)
            }
            Err(said) => {
                self.say_so(said);
                None
            }
        }
    }

    /// The session shown, for a command to act on.
    pub(super) fn here(&self) -> Here<'_> {
        Here {
            mirror: self.current_mirror(),
            online: self.connection == Connection::Online,
        }
    }

    /// Which profiles a new session can be of: read once for each
    /// connection, so that the ones a page unasked offers are the owner's.
    pub(super) fn profiles(&mut self) {
        self.profiles_tag = self.tagged("read", |tag| Up::Profiles { tag });
        if self.profiles_tag.is_some() {
            self.profiles_for = Some(self.generation);
        }
    }

    /// Asks the owner which models its configuration offers, and returns the
    /// tag the reply will carry, where there is a connection to ask on.
    pub(super) fn models(&mut self) -> Option<u64> {
        self.tagged("read", |tag| Up::Models { tag })
    }

    /// A session of the profile chosen for it, running its shells where the
    /// person said, in its home: an empty profile and directory are the
    /// owner's to fill.
    pub(super) fn create(&mut self) {
        if self.creating.is_some() {
            self.tell_problem("a session is already being made");
            return;
        }
        let picks = self.fresh.picks.clone();
        let shells = (self.fresh.shells.iter())
            .map(|(name, target)| (Some(name.clone()), target.clone()))
            .collect();
        self.creating = self.tagged("made", |tag| {
            picks.create(tag, String::new(), shells, false)
        });
        // A fork is tagged under `creating` too: the choices in `fresh` go
        // to the session this tag makes, never to a fork.
        self.made_fresh = self.creating;
    }

    /// Numbers the file `name` a page is to upload for `session`: the page
    /// sends its bytes under the tag the answer carries, and the owner
    /// answers them by it.
    pub(super) fn start_upload(&mut self, session: &str, name: &str) {
        if self.connection != Connection::Online {
            self.say_so(Said::offline("attached"));
            return;
        }
        if !self.briefs.contains_key(session) {
            self.tell_problem(format!(
                "not attached: no session {session}: the list is what there is"
            ));
            return;
        }
        if !lh_core::media::name(name) {
            self.tell_problem(format!("not attached: {name:?} is not a file name"));
            return;
        }

        if !self.tray.can_add(session) {
            self.tell_problem(format!(
                "at most {} files can be attached",
                lh_core::media::FILES_LIMIT
            ));
            return;
        }

        self.tag = self.tag.saturating_add(1);
        self.upload_tag = Some(self.tag);
        let _ = self
            .tray
            .start_upload(self.tag, session.to_owned(), name.to_owned());
    }

    /// Releases an in-flight upload slot when the browser POST fails before
    /// reaching the owner; idempotent if the tag already finished.
    pub(super) fn cancel_upload(&mut self, tag: u64) {
        self.tray.cancel_upload(tag);
    }

    /// Takes one staged file out of what a prompt of `session` would carry:
    /// prefers exact `slot`, falling back to `id` for callers that only name
    /// the digest. Nothing is sent: the owner still holds the file.
    pub(super) fn detach(&mut self, session: &str, id: Option<&str>, slot: Option<u64>) {
        if let Some(slot) = slot {
            self.tray.detach_slot(session, slot);
        } else if let Some(id) = id {
            self.tray.detach_id(session, id);
        }
    }

    /// Sends a draft to the session on screen, with any `@MOUNT/PATH`
    /// mentions of the active profile's loadable files and every file the
    /// person attached to it.
    pub(super) fn send_prompt(&mut self, session: &str, text: String) {
        if self.connection != Connection::Online || !self.ready() {
            self.tell_problem("not sent: the session is not connected");
            return;
        }
        if self.selected.as_deref() != Some(session) {
            self.tell_problem("not sent: that is not the session on screen");
            return;
        }
        if self.tray.uploading(session) {
            self.tell_problem("not sent: a file is still arriving");
            return;
        }
        let has_files = !self.tray.staged(session).is_empty();
        if text.trim().is_empty() && !has_files {
            // Nothing written says what nothing written means: a session
            // that waits on the model goes on, and one that does not has
            // nothing to send.
            if self.can_continue() {
                return self.go_on(session);
            }

            self.tell_problem("not sent: nothing was written");
            return;
        }
        if text.len() > PROMPT_LIMIT {
            self.tell_problem("not sent: it is longer than a prompt may be");
            return;
        }
        let text = if text.trim().is_empty() {
            String::new()
        } else {
            text
        };
        if self.pending().is_some() {
            self.tell_problem("not sent: a prompt of this page is unresolved");
            return;
        }

        let files = self.tray.take_for_prompt(session);

        let Some(hot) = self.mirrors.get_mut(session) else {
            // Nothing was sent, so the files stay the person's to send.
            self.tray.restore_refused(session, &files);
            return;
        };
        let session_profile = &hot.mirror.glance.profile;
        let load = if self.loadable_profile.as_deref() == Some(session_profile.as_str()) {
            Loadable::mentioned(&text, &self.loadable)
        } else {
            Vec::new()
        };
        self.key = self.key.saturating_add(1);
        let (key, generation) = (self.key, self.generation);
        let up = hot
            .mirror
            .send_prompt(&mut self.tag, key, text, load, files, generation);
        self.send(up);
        self.submitted = true;
    }

    /// Keeps what is typed in `session` and not sent as the session's draft,
    /// beside the session's log, so that a page that goes does not take it.
    /// The save is written from the revision of the draft the page knows; the
    /// owner takes it only from the one it holds, and a save from another is
    /// answered by the draft it holds, which the page joins with its own.
    pub(super) fn save_draft(&mut self, session: &str, text: String, caret: usize, from: u64) {
        // Nothing is sent over a connection that is not there: the page holds
        // the text, and saves it when one is.
        if self.connection != Connection::Online {
            return;
        }
        if text.len() > PROMPT_LIMIT {
            self.tell_problem("not saved: the draft is longer than a prompt may be");
            return;
        }

        self.tag = self.tag.saturating_add(1);
        let tag = self.tag;
        self.drafting.insert(session.to_owned(), tag);
        self.send(Up::Draft {
            tag,
            session: session.to_owned(),
            caret: bytes_at(&text, caret),
            text,
            from,
        });
    }

    /// Sends the unresolved prompt again, under the key it already has.
    pub(super) fn retry(&mut self) {
        if !self.ready() {
            self.tell_problem("not sent: the session is not connected");
            return;
        }
        let Some((pending_session, _)) = self.pending() else {
            self.tell_problem("nothing is unresolved");
            return;
        };
        let pending_session = pending_session.to_owned();
        if self.selected.as_deref() != Some(pending_session.as_str()) {
            self.tell_problem("not sent: that prompt is of a session not on screen");
            return;
        }
        let (mut tag, generation) = (self.tag, self.generation);
        let Some(hot) = self.mirrors.get_mut(&pending_session) else {
            return;
        };
        if let Some(up) = hot.mirror.retry_prompt(&mut tag, generation) {
            self.tag = tag;
            self.send(up);
        }
    }

    /// Stops the turn of the session on screen, if the control is the one
    /// showing now.
    pub(super) fn stop(&mut self, session: &str, token: &str) {
        if self.selected.as_deref() != Some(session) || self.connection != Connection::Online {
            self.tell_problem("that stop is out of date");
            return;
        }
        if self.stop_token().as_deref() != Some(token) {
            self.tell_problem("that stop is out of date");
            return;
        }
        self.send(Up::Stop {
            session: session.to_owned(),
            children: true,
        });
        self.stopping = true;
    }

    /// Answers the call the owner asks about, if the control is the one
    /// showing now. Nothing else gives consent.
    pub(super) fn answer(&mut self, session: &str, token: &str, allow: bool, note: Option<String>) {
        let Some(asking) = self.asking() else {
            self.tell_problem("there is no question to answer");
            return;
        };
        if self.selected.as_deref() != Some(session) || asking.out.token != token {
            self.tell_problem("that approval is out of date: read it again");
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
            self.tell_problem("not sent: the note is longer than a prompt may be");
            return;
        }

        self.send(Up::Answer {
            session: asking.session.clone(),
            call: asking.wire.clone(),
            approval,
            note,
        });
        self.approvals.mark_answered(&asking.session, &asking.wire);
        if let Some(hot) = self.mirrors.get_mut(&asking.session) {
            hot.mirror.mark_answered(asking.wire);
        }
        self.review_focus = None;
        self.stopping = false;
    }

    /// Steps the approval queue beneath the session on screen, if the
    /// control is the one showing now: to the one after it, or to the one
    /// before it. Nothing is sent: what the person answers is the one shown,
    /// and the token is the one they looked at.
    pub(super) fn review(&mut self, session: &str, token: &str, way: ReviewWay) {
        let fresh = self.asking().is_some_and(|asking| {
            self.selected.as_deref() == Some(session) && asking.out.token == token
        });

        if !fresh {
            self.tell_problem("that approval is out of date: read it again");
            return;
        }

        let items = self.approval_queue();
        let total = items.len();

        if total <= 1 {
            self.tell_problem("no other approval is waiting");
            return;
        }

        let idx = self.review_index(&items);
        let next = match way {
            ReviewWay::Next => (idx + 1) % total,
            ReviewWay::Prev => (idx + total - 1) % total,
        };
        let focus = (items[next].session.to_owned(), items[next].call.id.clone());

        self.review_focus = Some(focus);
    }

    /// Sends the queued prompts of the session on screen into the turn
    /// running now.
    pub(super) fn steer(&mut self, session: &str) {
        if self.selected.as_deref() != Some(session) || !self.ready() {
            return;
        }
        if self.asking().is_some() {
            self.tell_problem("decide the pending approval first");
            return;
        }
        if self.current_mirror().glance.queue.is_empty() {
            self.tell_problem("nothing is queued to send now");
            return;
        }

        self.send(Up::Steer {
            session: session.to_owned(),
        });
    }

    /// Goes back to before the prompt `block` names, once the person
    /// confirms: the control the transcript draws on a prompt of this
    /// session. A click that is no longer the control's says why it did
    /// nothing, rather than nothing at all.
    pub(super) fn rewind_block(&mut self, session: &str, block: &str) {
        if self.selected.as_deref() != Some(session) {
            self.tell_problem("not rewound: that is not the session on screen");
            return;
        }
        if !self.ready() {
            self.say_so(Said::offline("rewound"));
            return;
        }
        if self.current_mirror().status.is_some() {
            self.tell("a turn runs: go back when it ends");
            return;
        }

        // The context a rewind keeps is what was there before the prompt.
        let prompt = blocks::named(block).filter(|id| id.part == Part::User);
        let Some(to) = prompt.and_then(|id| id.seq.checked_sub(1)) else {
            self.tell_problem("not rewound: that is not a prompt");
            return;
        };
        // What stands at the point before the prompt is what the confirmation
        // says: the person's own words, or what a call asks for. A branch end
        // stands before nothing, and the confirmation says that too.
        let text = {
            let timeline = self.current_mirror().history().timeline();
            point_at(timeline, to).map(|at| lh_view::point_before(&timeline.points()[at]))
        };
        let text = match text {
            Ok(text) => text,
            Err(why) => {
                self.say_so(why.said());
                return;
            }
        };

        self.rewind_confirm(session, to, text.as_deref());
    }

    /// Asks the session to go on with the turn that failed or was stopped,
    /// with no new prompt, if the control is the one showing now.
    /// Goes on with the turn the log ended last, with nothing of the person's
    /// written: what the state said was there to go on with.
    fn go_on(&mut self, session: &str) {
        if self.selected.as_deref() != Some(session) {
            self.tell_problem("that is not the session on screen");
            return;
        }

        self.tagged("continued", |tag| Up::Continue {
            tag,
            session: session.to_owned(),
        });
    }

    /// Reads records before the window shown.
    pub(super) fn earlier(&mut self, session: &str) {
        if self.selected.as_deref() != Some(session) {
            self.tell_problem("that page is not on screen");
            return;
        }
        if !self.ready() {
            self.say_so(Said::offline("read"));
            return;
        }
        if !self.older() {
            self.tell("the session begins here");
            return;
        }
        let Some(hot) = self.mirrors.get_mut(session) else {
            return;
        };
        if hot.mirror.reading() {
            return;
        }
        if hot.projection_cut || !hot.mirror.earlier_fits() {
            self.tell_problem("earlier history is outside this window's limit");
            return;
        }
        hot.further = true;
    }

    /// Switches back to the session shown before this one.
    pub(super) fn before(&mut self) {
        let Some(prev) = self.previous_selected.clone() else {
            self.tell("no other session was shown yet");
            return;
        };
        if !self.briefs.contains_key(&prev) {
            self.previous_selected = None;
            self.tell_problem("the previous session is no longer listed");
            return;
        }
        self.show(Some(prev));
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
                hot.visible_end == Some(*seq) && hot.mirror.seen() != Some(*seq) && ready
            });
            hot.mirror.sample_seen(eligible, now_ms)
        };

        if let Some(up) = up {
            self.send(up);
        }
    }

    /// What rings at this look, if anything does.
    pub(super) fn alert(&mut self, now_ms: u64, away: bool, rings: Rings) {
        let notify = Notify {
            on: match rings {
                Rings::All => vec![Need::Asks, Need::Failed, Need::Done],
                Rings::Needed => vec![Need::Asks, Need::Failed],
                Rings::Off => Vec::new(),
            },
            ..Notify::default()
        };
        let shown = self.selected.as_deref().unwrap_or_default();

        self.ring = self
            .alerts
            .ring(now_ms, away, shown, &self.briefs, &notify, |id| {
                label(&self.briefs, id)
            });
    }

    /// The session did not take a prompt this page sent: the person has it
    /// again, and it is theirs to send as a new one.
    pub(super) fn refused_prompt(&mut self, tag: u64, error: &WireError) -> bool {
        let refused = self
            .mirrors
            .values_mut()
            .find_map(|hot| {
                let pending = hot.mirror.settle(tag)?;
                Some((hot.mirror.session().to_owned(), pending))
            })
            .or_else(|| self.stranded.take_if(|(_, p)| p.tag == tag));

        let Some((session, pending)) = refused else {
            return false;
        };

        if self.briefs.contains_key(&session) {
            self.tray.restore_refused(&session, &pending.files);
        } else {
            self.tray.settle_prompt(&session);
        }
        self.tell_problem(format!("not sent: {}", error_words(error)));
        self.refused = Some(Refused {
            session,
            text: pending.text,
        });
        true
    }
}

/// The byte a text field's caret is at: a page counts the text in the units
/// its fields do, and the owner counts bytes.
pub(super) fn bytes_at(text: &str, at: usize) -> usize {
    let mut units = 0;

    for (index, ch) in text.char_indices() {
        if units >= at {
            return index;
        }
        units += ch.len_utf16();
    }

    text.len()
}

/// The place in the units a text field counts that the byte `at` is at.
pub(super) fn page_at(text: &str, at: usize) -> usize {
    let at = at.min(text.len());

    (text.char_indices())
        .take_while(|(index, _)| *index < at)
        .map(|(_, ch)| ch.len_utf16())
        .sum()
}
