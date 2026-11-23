//! What a page asks of the coordinator, and what follows only from it.
//!
//! Every action is a value the person made: a selection, a draft, a stop, an
//! answer, a page of history, a request to go on. What the coordinator sends
//! follows from the state it holds, never from what a page says the owner
//! should hear.

use super::{Connection, Coordinator, PAGE, Pending, WindowBytes};
use crate::state::Refused;
use lh_core::{conversation::PROMPT_LIMIT, policy::Approval};
use lh_session::{
    protocol::{Mirror, Up, WireError},
    record::{Accepted, Seq},
};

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
        if let Some(old) = self.selected.take() {
            self.send(Up::Leave { session: old });
        }
        self.reset_window();
        self.selected = session;
    }

    /// Forgets the window of the session shown: another session is followed
    /// from its own head, and what was read of the last is left.
    fn reset_window(&mut self) {
        self.mirror = Mirror::new(PAGE);
        self.window_bytes = WindowBytes::default();
        self.subscribing = false;
        self.head = false;
        self.head_next = 0;
        self.reading = None;
        self.pages = 0;
        self.further = false;
        self.capped = false;
        self.trimmed = false;
        self.oversize_at = None;
        self.visible_end = None;
        self.answered = None;
        self.dwell.forget();
        self.seen = None;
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

    /// Sends a draft to the session on screen.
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
        if self.pending.is_some() {
            self.notice = Some("not sent: a prompt of this page is unresolved".into());
            return;
        }

        self.tag = self.tag.saturating_add(1);
        self.key = self.key.saturating_add(1);
        self.pending = Some(Pending {
            tag: self.tag,
            session: session.to_owned(),
            key: self.key,
            text: text.clone(),
            at: self.mirror.history().next(),
            uncertain: false,
            sent_in: self.generation,
        });
        self.send(Up::Prompt {
            tag: self.tag,
            session: session.to_owned(),
            key: self.key,
            text,
            load: Vec::new(),
        });
        self.submitted = true;
    }

    /// Sends the unresolved prompt again, under the key it already has.
    pub(super) fn retry(&mut self) {
        if !self.ready() {
            self.notice = Some("not sent: the session is not connected".into());
            return;
        }
        let Some(pending) = self.pending.as_ref() else {
            self.notice = Some("nothing is unresolved".into());
            return;
        };
        if self.selected.as_deref() != Some(pending.session.as_str()) {
            self.notice = Some("not sent: that prompt is of a session not on screen".into());
            return;
        }
        let _ = pending;
        self.tag = self.tag.saturating_add(1);
        let tag = self.tag;
        let prompt = {
            let pending = self.pending.as_mut().expect("checked");
            pending.tag = tag;
            pending.uncertain = false;
            pending.sent_in = self.generation;
            pending.prompt()
        };
        self.send(prompt);
    }

    /// Sends the prompt again on a connection that has just begun, and only
    /// where it is still the session on screen: the session takes a key once.
    pub(super) fn replay(&mut self) {
        let Some(pending) = self.pending.as_ref() else {
            return;
        };
        if pending.sent_in == self.generation
            || self.selected.as_deref() != Some(pending.session.as_str())
            || self.mirror.history().first() > pending.at
        {
            return;
        }
        let _ = pending;
        self.tag = self.tag.saturating_add(1);
        let tag = self.tag;
        let prompt = {
            let pending = self.pending.as_mut().expect("checked");
            pending.tag = tag;
            pending.sent_in = self.generation;
            pending.uncertain = false;
            pending.prompt()
        };
        self.send(prompt);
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
        self.answered = Some(asking.wire);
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
        if self.connection != Connection::Online || !self.head {
            self.notice = Some("not read: there is no connection".into());
            return;
        }
        if !self.older() {
            self.notice = Some("the session begins here".into());
            return;
        }
        if self.reading.is_some() {
            return;
        }
        if self.projection_cut || !self.earlier_fits() {
            self.notice = Some("earlier history is outside this window's limit".into());
            return;
        }
        // One page of reading is one operation: the pages of the last are
        // not this one's bound.
        self.pages = 0;
        self.further = true;
    }

    /// What the page says is in sight, on its own clock.
    pub(super) fn sight(&mut self, session: Option<String>, seq: Option<String>, now_ms: u64) {
        let eligible = match (session, seq) {
            (Some(session), Some(seq)) if self.selected.as_deref() == Some(session.as_str()) => {
                seq.parse::<Seq>().ok()
            }
            _ => None,
        };
        let eligible = eligible.filter(|seq| {
            self.visible_end == Some(*seq) && self.seen != Some(*seq) && self.ready()
        });

        let Some(seq) = self.dwell.sample(eligible, now_ms) else {
            return;
        };
        let Some(session) = self.selected.clone() else {
            return;
        };

        self.seen = Some(seq);
        self.send(Up::Seen { session, seq });
    }

    /// The session took a prompt this page sent.
    pub(super) fn took(&mut self, input: &Accepted, session: &str) {
        let ours = self.client.as_deref() == Some(input.client.as_str());
        let taking = self
            .pending
            .as_ref()
            .is_some_and(|pending| ours && pending.session == session && pending.key == input.key);

        if taking {
            self.pending = None;
        }
    }

    /// The session did not take a prompt this page sent: the person has it
    /// again, and it is theirs to send as a new one.
    pub(super) fn refused_prompt(&mut self, tag: u64, error: &WireError) -> bool {
        let Some(pending) = self.pending.take_if(|pending| pending.tag == tag) else {
            return false;
        };

        self.notice = Some(format!("not sent: {}", error.summary));
        self.refused = Some(Refused {
            session: pending.session,
            text: pending.text,
        });
        true
    }
}
