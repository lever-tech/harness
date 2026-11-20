//! How long an end of a turn stays in sight before it counts as looked at.
//!
//! A terminal and a page both say, at the time it is, what is in sight now;
//! this says when what is in sight has stayed long enough to be said seen.
//! What is in sight at all (the session shown, the history at its end, a
//! surface in focus, no menu over it) is the surface's to decide: nothing
//! here knows focus, a menu, a scroll position or a connection, and time
//! arrives as a value, never from a clock.
use lh_session::record::Seq;

/// How long an end must stay in sight before it counts as looked at.
pub const DWELL_MS: u64 = 1_000;

/// One end of a log, watched until it has been in sight for [`DWELL_MS`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dwell {
    /// The end watched, and when the watch began.
    watched: Option<(Seq, u64)>,
}

impl Dwell {
    /// Says what is in sight at `now_ms`. An end other than the one watched
    /// begins a watch at that time; the end watched is given back once, when
    /// [`DWELL_MS`] have passed, and nothing before then.
    pub fn sample(&mut self, in_sight: Option<Seq>, now_ms: u64) -> Option<Seq> {
        let Some(end) = in_sight else {
            self.watched = None;
            return None;
        };

        match self.watched {
            Some((watched, since)) if watched == end => {
                if now_ms < since.saturating_add(DWELL_MS) {
                    return None;
                }

                self.watched = None;
                Some(end)
            }

            _ => {
                self.watched = Some((end, now_ms));
                None
            }
        }
    }

    /// When the end watched will have been in sight long enough.
    pub fn due(&self) -> Option<u64> {
        self.watched
            .map(|(_, since)| since.saturating_add(DWELL_MS))
    }

    /// Nothing is watched: another session is on screen.
    pub fn forget(&mut self) {
        self.watched = None;
    }
}
