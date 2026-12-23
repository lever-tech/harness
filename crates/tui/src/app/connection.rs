//! A connection that went. The owner's log is the truth and the client
//! keeps its name, so coming back needs no more than asking again: every
//! session held is followed anew, and a prompt goes again under its key.
use super::{App, Intent};
use lh_client::protocol::Up;

/// The wait before the second attempt; each later one waits twice as long.
const AGAIN_MS: u64 = 500;
/// The longest wait between two attempts.
const AGAIN_MOST_MS: u64 = 8_000;

impl App {
    /// The connection went, or an attempt to have one again failed for
    /// `why`. The first attempt is made at once.
    pub(super) fn lose(&mut self, why: Option<String>, now_ms: u64) {
        let wait = match self.tries {
            0 => 0,
            tries => (AGAIN_MS << (tries - 1).min(16)).min(AGAIN_MOST_MS),
        };
        self.tries = self.tries.saturating_add(1);
        self.again = Some(now_ms.saturating_add(wait));

        self.notice = None;
        // Half a sequence is no state to keep across a connection that went:
        // its second key would run a command the person began before it.
        self.pending.clear();
        self.lost = Some(match why {
            Some(why) => format!("no connection to lh ({why}): trying again"),
            None => "the connection to lh is gone: connecting again".into(),
        });

        self.approvals.clear();
        for view in self.views() {
            view.lose();
            view.deferred.clear();
        }
        self.creating = None;
        self.origin.picks.lose();
        // A `Done` that answers the delete asked for is gone with the
        // connection: nothing is promised about it from here.
        self.deleting = None;
        self.fetching_context = None;
        self.applying_edit = None;
        self.along.lose();
        self.tray.lost();
        self.upload_notes.clear();
    }

    /// The surface is connected again.
    pub(super) fn find(&mut self, intents: &mut Vec<Intent>) {
        self.lost = None;
        // Whatever was typed while there was no connection has a way to go
        // now: the saves that could not fall due fall due at once.
        self.resave();
        self.again = None;
        self.tries = 0;
        self.connections += 1;
        self.watching = true;

        self.tag += 1;
        intents.push(Intent::Send(Up::Watch));
        intents.push(Intent::Send(Up::Recall { tag: self.tag }));
        self.want(intents);
    }
}
