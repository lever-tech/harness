//! What a page is connected to, and the list the owner keeps.
//!
//! A connection says what a page may speak over, never what a session says:
//! greeting the owner, taking the roster, and the way a session that leaves
//! strands a prompt whose fate nothing can settle.

use super::{Connection, Coordinator, Hello, Pending};
use crate::{action::valid_client, state::Recovered};
use lh_session::{
    protocol::{Up, VERSION, WireError},
    roster::Brief,
};
use std::collections::BTreeMap;

impl Coordinator {
    /// The stream a page opened is up: greet the owner as this page, and
    /// ask for the list.
    pub(super) fn connect(&mut self, client: &str, utc_offset_seconds: i32) {
        if !valid_client(client) {
            self.notice = Some("a page's name is sixteen hex digits, not all zero".into());
            return;
        }
        let fresh = self.client.as_deref() != Some(client);
        self.client = Some(client.to_owned());
        self.utc_offset_seconds = utc_offset_seconds.clamp(-43_200, 50_400);
        self.connected = true;
        self.generation = self.generation.saturating_add(1);
        self.hello = Hello::Unknown;
        self.watched = false;
        self.snapshot = true;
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
        self.stopping = false;
        self.dwell.forget();
        self.mirror.lose();

        if fresh {
            // Another document: it replays nothing, and what it sent under
            // its own name is not this page's.
            self.pending = None;
            self.recovered = None;
            self.key = 0;
            self.briefs.clear();
            self.selected = None;
            self.creating = None;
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
        self.subscribing = false;
        self.head = false;
        self.head_next = 0;
        self.reading = None;
        self.pages = 0;
        self.further = false;
        self.mirror.lose();
        self.dwell.forget();
        if self.answered.take().is_some() {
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
        if let Some(pending) = self.pending.as_mut() {
            pending.uncertain = true;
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
            self.watched = true;
            self.settle();
            for id in &left {
                self.departed(id, "left the list");
            }

            return;
        }

        for brief in briefs {
            self.briefs.insert(brief.id.clone(), brief);
        }
        self.watched = true;
        self.settle();
    }

    pub(super) fn on_gone(&mut self, sessions: Vec<String>, how: &str) {
        for id in &sessions {
            self.departed(id, how);
        }
    }

    /// A session left the list: there is none to follow, and nothing this
    /// page holds can settle a prompt to it. The text of such a prompt is
    /// kept, with the fact that it may have arrived.
    fn departed(&mut self, id: &str, how: &str) {
        self.briefs.remove(id);

        if self.selected.as_deref() == Some(id) {
            self.show(None);
            self.notice = Some(format!("the session on screen {how}"));
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.session == id)
        {
            self.strand(how);
        }
    }

    /// The session of the prompt in the air is no longer one the owner
    /// lists: no record of it, its queue or its refusal can come, so the
    /// prompt stops holding the page's one slot. Its text is kept whole,
    /// uncertain, where the person can take it.
    fn strand(&mut self, how: &str) {
        if self.recovered.is_some() {
            // One kept prompt is what the state carries: until the person
            // clears it, the second one stays in the air, uncertain.
            if let Some(pending) = self.pending.as_mut() {
                pending.uncertain = true;
                self.notice = Some(format!(
                    "the prompt to {} cannot be confirmed: clear the held prompt to send another",
                    pending.session
                ));
            }
            return;
        }

        let Some(Pending { session, text, .. }) = self.pending.take() else {
            return;
        };
        self.notice = Some(format!(
            "the prompt to {session} may have arrived: the session {how}"
        ));
        self.recovered = Some(Recovered { session, text });
    }

    /// Puts the kept prompt away: the person has its text, and the slot it
    /// held is free.
    pub(super) fn dismiss_recovered(&mut self) {
        self.recovered = None;

        // A prompt that waited for that slot takes it now: its own session
        // left the list too, and no page holds words nothing can settle.
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !self.briefs.contains_key(&pending.session))
        {
            self.strand("left the list");
        }
    }

    pub(super) fn on_created(&mut self, tag: u64, session: String) {
        if self.creating != Some(tag) {
            return;
        }
        self.creating = None;

        // Created is the authority for a new draft. It need not be in any
        // roster until the first record, but the creator can work in it now.
        self.show(Some(session));
    }

    pub(super) fn on_replied(&mut self, tag: u64, error: Option<WireError>) {
        if self
            .reading
            .as_ref()
            .is_some_and(|reading| reading.tag == tag)
        {
            self.reading = None;
            self.capped = true;
        }
        let making = self.creating == Some(tag);
        if making {
            self.creating = None;
        }
        if self.profiles_tag == Some(tag) {
            self.profiles_tag = None;
        }
        let Some(error) = error else {
            self.pending.take_if(|pending| pending.tag == tag);
            return;
        };
        if self.refused_prompt(tag, &error) {
            return;
        }

        self.notice = Some(match making {
            true => format!("the session was not made: {}", error.summary),
            false => format!("not done: {}", error.summary),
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
