//! How long an end of a turn stays in sight before it counts as looked at.
//!
//! A terminal and a page both say, at the time it is, what is in sight now;
//! this says when what is in sight has stayed long enough to be said seen.
//! What is in sight at all (the session shown, the history at its end, a
//! surface in focus, no menu over it) is the surface's to decide: nothing
//! here knows focus, a menu, a scroll position or a connection, and time
//! arrives as a value, never from a clock.
use crate::record::Seq;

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

#[cfg(test)]
mod tests {
    use super::{DWELL_MS, Dwell};

    #[test]
    fn an_end_is_seen_once_it_has_stayed_in_sight_for_a_second() {
        let mut dwell = Dwell::default();

        assert_eq!(dwell.due(), None, "nothing is watched yet");
        assert_eq!(dwell.sample(Some(4), 100), None);
        assert_eq!(dwell.due(), Some(100 + DWELL_MS));

        assert_eq!(dwell.sample(Some(4), 1_099), None, "not yet the second");
        assert!(dwell.due().is_some(), "it is still watched");

        assert_eq!(
            dwell.sample(Some(4), 1_100),
            Some(4),
            "seen once the dwell has passed"
        );
        assert_eq!(dwell.due(), None, "what was seen is no longer watched");

        assert_eq!(dwell.sample(Some(4), 1_100), None, "a watch begins again");
        assert_eq!(dwell.due(), Some(2_100));
    }

    #[test]
    fn leaving_or_changing_the_end_resets_the_watch() {
        let mut dwell = Dwell::default();

        dwell.sample(Some(4), 0);
        assert_eq!(
            dwell.sample(Some(5), 900),
            None,
            "a newer turn begins its own watch"
        );
        assert_eq!(dwell.due(), Some(1_900));

        assert_eq!(dwell.sample(None, 1_500), None, "nothing is in sight");
        assert_eq!(dwell.due(), None);

        assert_eq!(dwell.sample(Some(5), 1_800), None);
        assert_eq!(dwell.sample(Some(5), 2_799), None);
        assert_eq!(dwell.due(), Some(2_800));
        assert_eq!(dwell.sample(Some(5), 2_800), Some(5));
    }

    #[test]
    fn forgetting_drops_the_watch_when_another_session_is_shown() {
        let mut dwell = Dwell::default();

        dwell.sample(Some(4), 100);
        assert_eq!(dwell.due(), Some(1_100));

        dwell.forget();
        assert_eq!(dwell.due(), None);
        assert_eq!(dwell.sample(Some(4), 1_100), None, "the watch begins again");
    }

    #[test]
    fn a_late_clock_does_not_wrap() {
        let mut dwell = Dwell::default();
        let last = u64::MAX;

        dwell.sample(Some(7), last - 10);
        assert_eq!(dwell.due(), Some(last), "the time saturates, never wraps");
        assert_eq!(dwell.sample(Some(7), last), Some(7));
    }
}
