//! Time as a value: a mark on the run's own clock, and a wall-clock instant,
//! both in whole milliseconds. Reading a clock, sleeping, and scheduling are
//! the host's.
use serde::{Deserialize, Serialize};

/// A mark on the run's clock, in milliseconds since that clock began. It is
/// only comparable with marks of the same clock, and only subtraction is
/// meaningful: a turn's duration is one mark less another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Moment(u64);
impl Moment {
    pub const fn from_millis(ms: u64) -> Self {
        Self(ms)
    }
    pub const fn millis(self) -> u64 {
        self.0
    }
    /// This mark moved later by `ms`: the moment a delay a view waits out
    /// ends at.
    pub fn after(self, ms: u64) -> Self {
        Self(self.0.saturating_add(ms))
    }
    /// The milliseconds from `earlier` to this mark: zero if it is the later
    /// one, so a clock that appears to go backwards costs a duration, never a
    /// panic.
    pub fn since(self, earlier: Self) -> u64 {
        self.0.saturating_sub(earlier.0)
    }
}

/// A wall-clock instant, in Unix milliseconds: when a session began, or what
/// `started` and `done` carry. Zero, for a time before 1970.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Wall(u64);
impl Wall {
    pub const fn from_millis(ms: u64) -> Self {
        Self(ms)
    }
    pub const fn millis(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_spans_forward_only_and_a_wall_time_is_its_number() {
        let start = Moment::from_millis(1_000);
        assert_eq!(Moment::from_millis(1_750).since(start), 750);
        assert_eq!(
            start.since(Moment::from_millis(1_750)),
            0,
            "never backwards"
        );
        assert_eq!(Moment::default(), Moment::from_millis(0));
        assert_eq!(Moment::from_millis(5).after(400), Moment::from_millis(405));
        assert_eq!(Moment::from_millis(u64::MAX).after(1).millis(), u64::MAX);
        assert_eq!(Moment::from_millis(9).millis(), 9);
        assert!(Moment::from_millis(1) < Moment::from_millis(2));
        // Both are their own number on the wire: no wrapper object.
        assert_eq!(serde_json::to_string(&Moment::from_millis(7)).unwrap(), "7");
        assert_eq!(serde_json::to_string(&Wall::from_millis(8)).unwrap(), "8");
        assert_eq!(
            serde_json::from_str::<Wall>("1700000000000").unwrap(),
            Wall::from_millis(1_700_000_000_000)
        );
        assert_eq!(Wall::default(), Wall::from_millis(0));
    }
}
