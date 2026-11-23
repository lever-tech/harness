//! A connection that went. The owner's log is the truth and the client
//! keeps its name, so coming back needs no more than asking again: every
//! session held is followed anew, and a prompt goes again under its key.
use super::{App, Intent};
use lh_session::protocol::Up;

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
        self.lost = Some(match why {
            Some(why) => format!("no connection to lh ({why}): trying again"),
            None => "the connection to lh is gone: connecting again".into(),
        });

        for view in self.views() {
            view.lose();
        }
        self.creating = None;
        // A `Done` that answers the delete asked for is gone with the
        // connection: nothing is promised about it from here.
        self.deleting = None;
        self.along.lose();
    }

    /// The surface is connected again.
    pub(super) fn find(&mut self, intents: &mut Vec<Intent>) {
        self.lost = None;
        self.again = None;
        self.tries = 0;
        self.watching = true;

        self.tag += 1;
        intents.push(Intent::Send(Up::Watch));
        intents.push(Intent::Send(Up::Recall { tag: self.tag }));
        self.want(intents);

        // A prompt may have gone with the connection. The session takes a
        // key once, so one that arrived is not taken again.
        let mut tag = self.tag;
        for view in self.views() {
            if view.tracked.pending().is_some() {
                tag += 1;
                if let Some(up) = view.tracked.retry_prompt(tag, 0) {
                    intents.push(Intent::Send(up));
                }
            }
        }
        self.tag = tag;
    }
}
