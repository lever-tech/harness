//! What a page is connected to, and the list the owner keeps.
//!
//! A connection says what a page may speak over, never what a session says:
//! greeting the owner, taking the roster, and the way a session that leaves
//! strands a prompt whose fate nothing can settle.

use super::{Connection, Coordinator, Fresh, Hello};
use crate::state::Recovered;
use lh_session::{
    client::Pending,
    protocol::{Up, Uploaded, VERSION, WireError, valid_client},
    roster::{Attention, Brief},
};
use lh_view::{
    error_words,
    roster::{label, news},
    settings::Change,
};
use std::collections::BTreeMap;

impl Coordinator {
    /// The stream a page opened is up: greet the owner as this page, and
    /// ask for the list.
    pub(super) fn connect(&mut self, client: &str, utc_offset_seconds: i32, wall_ms: Option<u64>) {
        if !valid_client(client) {
            self.notice = Some("a page's name is sixteen hex digits, not all zero".into());
            return;
        }
        let fresh = self.client.as_deref() != Some(client);
        self.client = Some(client.to_owned());
        self.utc_offset_seconds = utc_offset_seconds.clamp(-43_200, 50_400);
        if let Some(wall_ms) = wall_ms {
            self.wall_ms = Some(wall_ms);
        }
        self.connected = true;
        self.generation = self.generation.saturating_add(1);
        self.hello = Hello::Unknown;
        self.watched = false;
        self.snapshot = true;
        self.stopping = false;
        self.profiles_tag = None;
        self.loadable_tag = None;
        self.loadable_profile = None;
        self.loadable.clear();
        self.asking = None;
        self.warming_tag = None;
        // An upload in flight on the last connection will not be answered on
        // this one: what the owner holds stays, what was arriving is gone.
        self.tray.lost();

        // Full sync on connect: emit all sections so a freshly loaded page
        // starts from authoritative coordinator state.
        self.roster_dirty = true;
        self.blocks_dirty = true;
        self.profiles_dirty = true;
        self.loadable_dirty = true;

        for hot in self.mirrors.values_mut() {
            hot.mirror.lose();
            hot.further = false;
            hot.visible_end = None;
            hot.visible_end_id = None;
            hot.withdrawing.clear();
        }

        if fresh {
            // Another document: it replays nothing, and what it sent under
            // its own name is not this page's.
            self.mirrors.clear();
            self.stranded = None;
            self.recovered = None;
            self.key = 0;
            self.briefs.clear();
            self.selected = None;
            self.previous_selected = None;
            self.creating = None;
            self.tray = lh_view::attachments::Tray::new();
        }

        self.settle();
        self.send(Up::Hello {
            version: VERSION,
            client: client.to_owned(),
            attended: true,
            build: String::new(),
        });
    }

    /// The stream went. What only a connection tells goes with it; what a
    /// prompt may have done stays, unresolved.
    pub(super) fn lost(&mut self) {
        self.connected = false;
        self.hello = Hello::Unknown;
        self.watched = false;
        self.snapshot = true;
        self.profiles_tag = None;
        self.loadable_tag = None;
        self.loadable_profile = None;
        self.asking = None;
        self.warming_tag = None;
        // A jump the owner took but did not write is one nothing here can
        // settle: the page waits on it no longer.
        self.rewinding = None;
        self.review_focus = None;
        self.tray.lost();
        self.blocks_dirty = true;
        self.loadable_dirty = true;

        let had_answered = self
            .current()
            .is_some_and(|hot| hot.mirror.answered().is_some())
            || self.approvals.has_answered();
        self.approvals.clear();

        for hot in self.mirrors.values_mut() {
            hot.mirror.lose();
            hot.further = false;
            hot.withdrawing.clear();
        }
        if let Some((_, pending)) = self.stranded.as_mut() {
            pending.uncertain = true;
        }

        if had_answered {
            self.notice =
                Some("the connection went while the answer was sent: it may have arrived".into());
        }
        self.settle();

        if self.stopping {
            self.stopping = false;
            self.notice =
                Some("the connection went while the stop was sent: it may be taken".into());
        }
        if self.creating.take().is_some() {
            self.notice = Some(
                "the connection went while a session was being made: the draft may not have opened"
                    .into(),
            );
        }
    }

    pub(super) fn on_hello(&mut self, version: u32) {
        if self.hello != Hello::Unknown {
            return;
        }
        self.hello = if version == VERSION {
            self.send(Up::Watch);
            Hello::Spoken
        } else {
            Hello::Else(version)
        };

        if let Hello::Else(version) = self.hello {
            self.notice = Some(format!(
                "this page speaks version {VERSION} and the owner speaks {version}"
            ));
        }
        self.settle();
    }

    /// Takes the list: the first after a watch is all of it, and the rest is
    /// what changed.
    pub(super) fn on_briefs(&mut self, briefs: Vec<Brief>) {
        self.roster_dirty = true;

        if self.snapshot {
            // The list of a connection that begins replaces the one before
            // it: what it does not hold is no session of the owner's now.
            self.snapshot = false;
            let listed: BTreeMap<String, Brief> = briefs
                .into_iter()
                .map(|brief| (brief.id.clone(), brief))
                .collect();
            let left: Vec<String> = self
                .briefs
                .keys()
                .filter(|id| !listed.contains_key(*id))
                .cloned()
                .collect();
            self.briefs = listed;
            self.approvals.clear();
            self.watched = true;
            self.settle();
            for id in &left {
                self.departed(id, "left the list");
            }

            return;
        }

        for brief in briefs {
            let id = brief.id.clone();
            let needs = matches!(
                brief.attention(),
                Attention::Asking | Attention::Failed | Attention::Unseen
            );
            let old = self.briefs.insert(id.clone(), brief);
            let began = old
                .is_some_and(|old| matches!(old.attention(), Attention::Running | Attention::Idle));

            if began && needs {
                let brief = &self.briefs[&id];
                self.notify = Some(format!("{}: {}", label(&self.briefs, &id), news(brief)));
            }
        }
        self.watched = true;
        self.settle();
    }

    pub(super) fn on_gone(&mut self, sessions: Vec<String>, how: &str) {
        if !sessions.is_empty() {
            self.roster_dirty = true;
        }
        for id in &sessions {
            self.departed(id, how);
        }
    }

    /// A session left the list: there is none to follow, and nothing this
    /// page holds can settle a prompt to it. The text of such a prompt is
    /// kept, with the fact that it may have arrived.
    fn departed(&mut self, id: &str, how: &str) {
        self.briefs.remove(id);
        self.approvals.remove(id);
        self.review_focus = None;
        self.roster_dirty = true;

        if self.previous_selected.as_deref() == Some(id) {
            self.previous_selected = None;
        }

        let was_selected = self.selected.as_deref() == Some(id);
        let removed = self.mirrors.remove(id);

        if removed.is_some() || was_selected {
            self.send(Up::Leave {
                session: id.to_owned(),
            });
        }
        if was_selected {
            self.selected = None;
            self.stopping = false;
            self.blocks_dirty = true;
            self.notice = Some(format!("the session on screen {how}"));
        }

        if let Some(pending) = removed.and_then(|mut hot| hot.mirror.take_pending()) {
            self.strand_pending(id.to_owned(), pending, how);
        }

        // A file of this session's, arriving or held, has no prompt to be
        // sent with now: it was not sent, and it is no longer this page's.
        if self.tray.clear_session(id) {
            self.notice = Some("not sent: the session is gone".into());
        }
    }

    /// The session of the prompt in the air is no longer one the owner
    /// lists: no record of it, its queue or its refusal can come, so the
    /// prompt stops holding the page's one slot. Its text is kept whole,
    /// uncertain, where the person can take it.
    fn strand_pending(&mut self, session: String, mut pending: Pending, how: &str) {
        if self.recovered.is_some() {
            // One kept prompt is what the state carries: until the person
            // clears it, the second one stays in the air, uncertain.
            pending.uncertain = true;
            self.notice = Some(format!(
                "the prompt to {session} cannot be confirmed: clear the held prompt to send another"
            ));
            self.stranded = Some((session, pending));
            return;
        }

        self.notice = Some(format!(
            "the prompt to {session} may have arrived: the session {how}"
        ));
        self.recovered = Some(Recovered {
            session,
            text: pending.text,
        });
    }

    /// Puts the kept prompt away: the person has its text, and the slot it
    /// held is free.
    pub(super) fn dismiss_recovered(&mut self) {
        self.recovered = None;

        // A prompt that waited for that slot takes it now: its own session
        // left the list too, and no page holds words nothing can settle.
        if let Some((session, pending)) = self.stranded.take() {
            self.strand_pending(session, pending, "left the list");
        }
    }

    pub(super) fn on_created(&mut self, tag: u64, session: String) {
        if self.creating != Some(tag) {
            return;
        }
        self.creating = None;

        // The effort chosen before the session was is set before anything is
        // sent to it, and the next new session starts from the defaults again.
        let fresh = match self.made_fresh.take() == Some(tag) {
            true => std::mem::take(&mut self.fresh),
            false => Fresh::default(),
        };
        if let Some(effort) = fresh.effort {
            let change = Change {
                effort: Some(effort),
                ..Change::default()
            };
            self.tagged("updated", |tag| change.into_up(session.clone(), tag));
        }

        // Created is the authority for a new draft or fork. It need not be in
        // any roster until the first record, but the creator can work in it now.
        self.show(Some(session));
    }

    /// The owner stored the file this page uploaded under `tag`: the session
    /// holds it now, and a prompt of this page's may name it. A session that
    /// left the list while it was arriving takes nothing.
    pub(super) fn on_uploaded(&mut self, tag: u64, session: String, file: Uploaded) {
        if !self.briefs.contains_key(&session) {
            if self.tray.cancel_upload(tag).is_some() {
                self.notice = Some("not sent: the session is gone".into());
            }
            return;
        }
        let _ = self.tray.finish_upload(tag, &session, file);
    }

    pub(super) fn on_replied(&mut self, tag: u64, error: Option<WireError>) {
        for hot in self.mirrors.values_mut() {
            hot.mirror.settle_read_failed(tag);
        }
        // An upload is no prompt: a refusal is about the file alone, and no
        // prompt of the person's is returned to the draft by it.
        if let Some(upload) = self.tray.fail_upload(tag) {
            if let Some(error) = error {
                self.notice = Some(format!("{}: {}", upload.name, error.summary));
            }

            return;
        }
        let making = self.creating == Some(tag);
        if making {
            self.creating = None;
        }
        if self.profiles_tag == Some(tag) {
            self.profiles_tag = None;
        }
        if self.loadable_tag == Some(tag) {
            // The files did not come: none of another profile's is offered.
            self.loadable_tag = None;
            self.loadable_dirty = true;
        }
        self.asking.take_if(|(asked, _)| *asked == tag);
        let warming = self.warming_tag == Some(tag);
        if warming {
            self.warming_tag = None;
        }
        // A save of the draft the owner did not keep: what is typed is the
        // page's still, so it hears why, and it is saved again.
        if let Some((session, _)) = self
            .drafting
            .iter()
            .find(|(_, written)| **written == tag)
            .map(|(session, written)| (session.clone(), *written))
        {
            self.drafting.remove(&session);
            self.draft_failed.insert(session);
            self.notice = Some(match error {
                Some(error) => format!("draft not saved: {error}"),
                None => "draft not saved".into(),
            });

            return;
        }

        let Some(error) = error else {
            for hot in self.mirrors.values_mut() {
                if hot.mirror.settle(tag).is_some() {
                    self.tray.settle_prompt(hot.mirror.session());
                }
            }
            self.stranded.take_if(|(_, pending)| pending.tag == tag);
            if warming {
                self.notice = Some("cache warmed".into());
            }
            return;
        };
        if self.refused_prompt(tag, &error) {
            return;
        }

        // A jump the owner did not take is no jump this page waits on: the
        // prompt at that point stays where it was, and a rewind of another
        // client's to the same one puts nothing in this page's draft.
        self.rewinding.take_if(|(asked, _, _, _)| *asked == tag);

        let why = error_words(&error);
        self.notice = Some(match making {
            true => format!("the session was not made: {why}"),
            false => format!("not done: {why}"),
        });
    }

    /// Whether a page should connect.
    pub(super) fn reconnect(&self) -> bool {
        self.connection == Connection::Offline
    }

    /// What the owner said of itself, and how that leaves the connection.
    fn settle(&mut self) {
        self.connection = if !self.connected {
            Connection::Offline
        } else {
            match (self.hello, self.watched) {
                (Hello::Else(_), _) => Connection::Incompatible,
                (Hello::Spoken, true) => Connection::Online,
                _ => Connection::Connecting,
            }
        };
    }
}
