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

/// A length of time in the two largest units it fills, as one line reads it:
/// `11m 09s`, `3h 07m`, `2d 05h`. The smaller unit always takes two digits, so
/// a value growing inside its larger unit keeps the columns it had — `2d 03h`
/// to `2d 23h` — and no unit is spent where its parent would be a hundred of
/// it. Under a minute it is the seconds there are, with no second unit: a
/// caller that says less than one says it before it comes here. `spaced` is
/// the cell between the units, which a compact caller spends on nothing.
pub fn span(seconds: u64, spaced: bool) -> String {
    let (big, big_unit, small, small_unit) = match seconds {
        s if s < 60 => return format!("{s}s"),
        s if s < 3_600 => (s / 60, "m", s % 60, "s"),
        s if s < 86_400 => (s / 3_600, "h", (s % 3_600) / 60, "m"),
        s => (s / 86_400, "d", (s % 86_400) / 3_600, "h"),
    };
    let gap = if spaced { " " } else { "" };

    format!("{big}{big_unit}{gap}{small:02}{small_unit}")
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

    #[test]
    fn a_span_is_its_two_largest_units() {
        for (seconds, spaced, compact) in [
            (0, "0s", "0s"),
            (59, "59s", "59s"),
            (60, "1m 00s", "1m00s"),
            (3599, "59m 59s", "59m59s"),
            (3600, "1h 00m", "1h00m"),
            // Eleven hours is hours, never the six hundred and sixty minutes
            // it also is.
            (39_632, "11h 00m", "11h00m"),
            (86_399, "23h 59m", "23h59m"),
            (86_400, "1d 00h", "1d00h"),
            (3 * 86_400 + 5 * 3_600 + 61, "3d 05h", "3d05h"),
            (9_000 * 86_400, "9000d 00h", "9000d00h"),
        ] {
            assert_eq!(span(seconds, true), spaced, "{seconds} s, spaced");
            assert_eq!(span(seconds, false), compact, "{seconds} s, compact");
        }
    }
}
